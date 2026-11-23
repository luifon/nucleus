//! The background jobs' templates, generated from one manifest
//! (`tools/jobs.toml`): a launchd plist per job in `tools/launchd/` and a
//! systemd user unit (plus a timer for a scheduled job) in `tools/systemd/`.
//!
//! The two platforms can no longer drift: both are rendered from the same
//! entry, `check` compares every generated template with the committed one,
//! and the crate's tests run that check against the checkout.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The manifest, relative to the workspace root.
pub const MANIFEST: &str = "tools/jobs.toml";
/// The first line of every generated template's header.
pub const GENERATED: &str = "GENERATED from tools/jobs.toml by `nucleus deploy units write`; do not edit.";
/// ADR-049 S6: the template line naming the job's kind in a swarm.
pub const SWARM_TAG: &str = "nucleus-swarm:";
/// ADR-049 S6: the kinds of `swarm = "…"` (ruling D-S6.1: every job is
/// installed and started on every node; a control job acts only on the
/// primary).
pub const SWARM_KINDS: &[&str] = &["control", "every-node"];

/// The workspace root inside the templates: the checkout the install script
/// runs from, substituted by tools/launchd/install.sh and
/// tools/systemd/install.sh (never a fixed folder under the home: the
/// homelab's checkout is not where the Mac's is).
pub const ROOT: &str = "__WORKSPACE_ROOT__";
const CLAUDE_BIN: &str = "__USER_HOME__/.local/bin/claude";
const MAC_PATH: &str = "__USER_HOME__/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin";
const LINUX_PATH: &str = "__USER_HOME__/.local/bin:__USER_HOME__/.cargo/bin:/usr/local/bin:/usr/bin:/bin";
/// ADR-049 S6: the generated list of the control jobs' commands (the role
/// gate at the start of every command a control job runs).
pub const CONTROL_JOBS_RS: &str = "core/src/swarm/control_jobs.rs";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub job: Vec<Job>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct At {
    pub hour: Option<u8>,
    pub minute: u8,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub name: String,
    pub description: String,
    /// ADR-049 S6: `control` (acts only on the primary) or `every-node`.
    /// Required: the generator refuses a job without it.
    #[serde(default)]
    pub swarm: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub claude: bool,
    #[serde(default)]
    pub workspace_env: bool,
    #[serde(default)]
    pub keep_alive: bool,
    #[serde(default)]
    pub interval: Option<u32>,
    #[serde(default)]
    pub calendar: Option<Vec<At>>,
    #[serde(default)]
    pub run_at_load: bool,
    #[serde(default)]
    pub throttle: Option<u32>,
    pub log: String,
    #[serde(default = "yes")]
    pub launchd: bool,
    #[serde(default = "yes")]
    pub systemd: bool,
    #[serde(default)]
    pub systemd_service: Vec<String>,
    /// launchd: a process the job leaves running is not killed when the
    /// job ends (`AbandonProcessGroup`; F-L, the window supervisor the
    /// generations-supervisor job starts in the background).
    #[serde(default)]
    pub launchd_abandon_process_group: bool,
    /// systemd calendar timers only: run a missed slot after boot
    /// (`Persistent=`). False for a job that must never run at start
    /// (review L11: the bots' daily recycle).
    #[serde(default = "yes")]
    pub persistent: bool,
}

fn yes() -> bool {
    true
}

/// When a job runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Schedule {
    KeepAlive,
    Interval(u32),
    Calendar(Vec<At>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Launchd,
    Systemd,
}

impl Job {
    pub fn schedule(&self) -> Result<Schedule> {
        match (self.keep_alive, self.interval, &self.calendar) {
            (true, None, None) => Ok(Schedule::KeepAlive),
            (false, Some(n), None) if n > 0 => Ok(Schedule::Interval(n)),
            (false, None, Some(c)) if !c.is_empty() => Ok(Schedule::Calendar(c.clone())),
            _ => bail!("job {}: give exactly one of keep_alive, interval (> 0) or calendar (non-empty)", self.name),
        }
    }

    /// The systemd unit name without suffix: `nucleus-<name>`, or the name
    /// itself when it already starts with `nucleus-`.
    pub fn unit(&self) -> String {
        if self.name.starts_with("nucleus-") { self.name.clone() } else { format!("nucleus-{}", self.name) }
    }

    fn workdir(&self) -> String {
        subst(self.workdir.as_deref().unwrap_or("{root}"))
    }

    fn log_path(&self) -> String {
        format!("{ROOT}/memory/{}", self.log)
    }

    /// The argv for `p`.
    pub fn argv(&self, p: Platform) -> Vec<String> {
        match (&self.command, &self.shell) {
            (Some(c), _) => c.iter().map(|a| subst(a)).collect(),
            (None, Some(s)) => {
                let shell = match p {
                    Platform::Launchd => "/bin/zsh",
                    Platform::Systemd => "/bin/bash",
                };
                vec![shell.into(), "-lc".into(), subst(s)]
            }
            (None, None) => Vec::new(),
        }
    }

    fn env(&self, p: Platform) -> Vec<(String, String)> {
        let mut env = vec![("TZ".to_string(), "__TZ__".to_string()), ("NUCLEUS_LOG".into(), "info".into()),
        ];
        if self.claude {
            env.push(("NUCLEUS_CLAUDE_BIN".into(), CLAUDE_BIN.into()));
        }
        if self.workspace_env {
            env.push(("NUCLEUS_WORKSPACE_ROOT".into(), ROOT.into()));
        }
        let path = match p {
            Platform::Launchd => MAC_PATH,
            Platform::Systemd => LINUX_PATH,
        };
        env.push(("PATH".into(), path.into()));
        env
    }

    fn header_lines(&self) -> Vec<String> {
        let mut out = vec![
            GENERATED.to_string(),
            format!("{SWARM_TAG} {}", self.swarm.as_deref().unwrap_or("")),
            self.description.clone(),
        ];
        if let Some(n) = &self.notes {
            out.push(String::new());
            out.extend(n.trim().lines().map(|l| l.trim_end().to_string()));
        }
        out
    }
}

fn subst(s: &str) -> String {
    s.replace("{bin}", &format!("{ROOT}/target/release/nucleus")).replace("{root}", ROOT)
}

impl Manifest {
    pub fn parse(text: &str) -> Result<Self> {
        let m: Manifest = toml::from_str(text).context("parsing tools/jobs.toml")?;
        m.validate()?;
        Ok(m)
    }

    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join(MANIFEST);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text)
    }

    fn validate(&self) -> Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        for j in &self.job {
            if j.name.is_empty() || !j.name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
                bail!("job name {:?}: lower-case letters, digits and `-` only", j.name);
            }
            if !seen.insert(j.unit()) {
                bail!("job {}: two jobs map to the unit {}", j.name, j.unit());
            }
            match j.swarm.as_deref() {
                Some(k) if SWARM_KINDS.contains(&k) => {}
                Some(k) => bail!("job {}: swarm = {k:?}; give one of {:?} (ADR-049 S6)", j.name, SWARM_KINDS),
                None => bail!("job {}: give swarm = \"control\" or \"every-node\" (ADR-049 S6: whether it acts only on the primary)", j.name),
            }
            if j.command.is_some() == j.shell.is_some() {
                bail!("job {}: give exactly one of command or shell", j.name);
            }
            if j.command.as_ref().is_some_and(|c| c.is_empty()) {
                bail!("job {}: command is empty", j.name);
            }
            if !j.launchd && !j.systemd {
                bail!("job {}: no platform", j.name);
            }
            if j.log.is_empty() || j.log.contains('/') {
                bail!("job {}: log is a file name under memory/", j.name);
            }
            if let Ok(Schedule::Calendar(c)) = j.schedule() {
                if c.iter().any(|a| a.minute > 59 || a.hour.is_some_and(|h| h > 23)) {
                    bail!("job {}: calendar time out of range", j.name);
                }
            }
            j.schedule()?;
            // ADR-049 S6: the role gate covers a control job only when it
            // runs the binary directly.
            if j.swarm.as_deref() == Some("control") && !j.keep_alive && !j.command.as_deref().is_some_and(|c| c.len() > 1 && c[0] == "{bin}") {
                bail!("job {}: a control job that starts, runs and ends runs `{{bin}} <command>` (the role gate is at the start of that command)", j.name);
            }
            for l in j.header_lines() {
                if l.contains("--") {
                    bail!("job {}: notes and description may not contain `--` (an XML comment)", j.name);
                }
            }
        }
        Ok(())
    }

    pub fn job(&self, name: &str) -> Option<&Job> {
        self.job.iter().find(|j| j.name == name)
    }

    /// ADR-049 S6: the command words (after the binary) of every control job
    /// that starts, runs and ends (an interval or a calendar job, not a
    /// resident one: resident processes are package S7's), sorted. A control
    /// job that does not run the `nucleus` binary directly is refused by
    /// [`Manifest::validate`]'s rule below.
    pub fn control_job_commands(&self) -> Vec<Vec<String>> {
        let mut v: Vec<Vec<String>> = self
            .job
            .iter()
            .filter(|j| j.swarm.as_deref() == Some("control") && !j.keep_alive)
            .filter_map(|j| match j.command.as_deref() {
                Some([bin, rest @ ..]) if bin == "{bin}" && !rest.is_empty() => Some(rest.to_vec()),
                _ => None,
            })
            .collect();
        v.sort();
        v
    }

    /// `core/src/swarm/control_jobs.rs`: the role gate's list (ADR-049 S6).
    pub fn control_jobs_rs(&self) -> String {
        let list = self
            .control_job_commands()
            .iter()
            .map(|c| {
                format!("&[{}]", c.iter().map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(", "))
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "// {GENERATED}\n\n/// The command words (after `nucleus`) of every control job that starts,\n/// runs and ends, from `tools/jobs.toml` (`swarm = \"control\"`, not\n/// `keep_alive`): the role gate at the start of each (ADR-049 S6).\npub const CONTROL_JOB_COMMANDS: &[&[&str]] = &[{list}];\n"
        )
    }

    /// Every generated template: path relative to the workspace root → text.
    pub fn render_all(&self) -> Result<BTreeMap<PathBuf, String>> {
        let mut out = BTreeMap::new();
        out.insert(PathBuf::from(CONTROL_JOBS_RS), self.control_jobs_rs());
        for j in &self.job {
            if j.launchd {
                out.insert(PathBuf::from(format!("tools/launchd/{}.plist.example", j.name)), plist(j)?,
                );
            }
            if j.systemd {
                out.insert(PathBuf::from(format!("tools/systemd/{}.service.example", j.unit())), service(j)?,
                );
                if let Some(t) = timer(j)? {
                    out.insert(PathBuf::from(format!("tools/systemd/{}.timer.example", j.unit())), t,
                    );
                }
            }
        }
        Ok(out)
    }
}

// ── launchd ────────────────────────────────────────────────────────────────

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn plist(j: &Job) -> Result<String> {
    let mut s = String::new();
    s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    s.push_str("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n");
    s.push_str("<!--\n");
    for l in j.header_lines() {
        if l.is_empty() {
            s.push('\n');
        } else {
            s.push_str(&format!("  {l}\n"));
        }
    }
    s.push_str("-->\n<plist version=\"1.0\">\n<dict>\n");
    s.push_str(&format!("    <key>Label</key>\n    <string>__LAUNCHD_PREFIX__.{}</string>\n", j.name));
    s.push_str("    <key>ProgramArguments</key>\n    <array>\n");
    for a in j.argv(Platform::Launchd) {
        s.push_str(&format!("        <string>{}</string>\n", xml(&a)));
    }
    s.push_str("    </array>\n");
    s.push_str(&format!("    <key>WorkingDirectory</key>\n    <string>{}</string>\n", xml(&j.workdir())));
    s.push_str("    <key>EnvironmentVariables</key>\n    <dict>\n");
    for (k, v) in j.env(Platform::Launchd) {
        s.push_str(&format!("        <key>{k}</key>\n        <string>{}</string>\n", xml(&v)));
    }
    s.push_str("    </dict>\n");
    match j.schedule()? {
        Schedule::KeepAlive => {}
        Schedule::Interval(n) => s.push_str(&format!("    <key>StartInterval</key>\n    <integer>{n}</integer>\n")),
        Schedule::Calendar(c) => {
            let entry = |a: &At| {
                match a.hour {
                Some(h) => format!(
                    "<dict><key>Hour</key><integer>{h}</integer><key>Minute</key><integer>{}</integer></dict>",
                    a.minute
                ),
                None => format!("<dict><key>Minute</key><integer>{}</integer></dict>", a.minute),
            }
            };
            s.push_str("    <key>StartCalendarInterval</key>\n    <array>\n");
            for a in &c {
                s.push_str(&format!("        {}\n", entry(a)));
            }
            s.push_str("    </array>\n");
        }
    }
    s.push_str(&format!("    <key>RunAtLoad</key>\n    <{}/>\n", j.run_at_load));
    if j.schedule()? == Schedule::KeepAlive {
        s.push_str("    <key>KeepAlive</key>\n    <true/>\n");
    }
    if let Some(t) = j.throttle {
        s.push_str(&format!("    <key>ThrottleInterval</key>\n    <integer>{t}</integer>\n"));
    }
    if j.launchd_abandon_process_group {
        s.push_str("    <key>AbandonProcessGroup</key>\n    <true/>\n");
    }
    let log = xml(&j.log_path());
    s.push_str(&format!("    <key>StandardOutPath</key>\n    <string>{log}</string>\n"));
    s.push_str(&format!("    <key>StandardErrorPath</key>\n    <string>{log}</string>\n"));
    s.push_str("</dict>\n</plist>\n");
    Ok(s)
}

// ── systemd ────────────────────────────────────────────────────────────────

/// One `ExecStart=` word: quoted when needed; `$` and `%` escaped so
/// systemd passes them literally (it expands `${VAR}` and specifiers).
pub fn systemd_word(a: &str) -> String {
    let escaped = a.replace('%', "%%").replace('$', "$$");
    let plain = !escaped.is_empty()
        && escaped.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+=:,@".contains(c));
    if plain {
        escaped
    } else {
        format!("\"{}\"", escaped.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

fn comment_block(j: &Job) -> String {
    let mut s = String::new();
    for l in j.header_lines() {
        if l.is_empty() {
            s.push_str("#\n");
        } else {
            s.push_str(&format!("# {l}\n"));
        }
    }
    s
}

pub fn service(j: &Job) -> Result<String> {
    let schedule = j.schedule()?;
    let mut s = comment_block(j);
    s.push_str("#\n# Rendered and installed by tools/systemd/install.sh (CLAUDE.md Rule 5:\n");
    s.push_str("# PATH and NUCLEUS_CLAUDE_BIN are set here, as in the launchd plist).\n");
    s.push_str(&format!("\n[Unit]\nDescription={}\n\n[Service]\n", j.description));
    match schedule {
        Schedule::KeepAlive => s.push_str("Type=simple\n"),
        _ => s.push_str("Type=oneshot\n"),
    }
    s.push_str(&format!("WorkingDirectory={}\n", j.workdir()));
    let argv: Vec<String> = j.argv(Platform::Systemd).iter().map(|a| systemd_word(a)).collect();
    s.push_str(&format!("ExecStart={}\n", argv.join(" ")));
    for (k, v) in j.env(Platform::Systemd) {
        s.push_str(&format!("Environment={k}={}\n", v.replace('%', "%%")));
    }
    s.push_str(&format!("StandardOutput=append:{}\n", j.log_path()));
    s.push_str(&format!("StandardError=append:{}\n", j.log_path()));
    match schedule {
        Schedule::KeepAlive => {
            s.push_str("Restart=always\n");
            s.push_str(&format!("RestartSec={}\n", j.throttle.unwrap_or(10)));
        }
        _ => s.push_str("TimeoutStartSec=infinity\n"),
    }
    for l in &j.systemd_service {
        s.push_str(l);
        s.push('\n');
    }
    if schedule == Schedule::KeepAlive {
        s.push_str("\n[Install]\nWantedBy=default.target\n");
    }
    Ok(s)
}

pub fn timer(j: &Job) -> Result<Option<String>> {
    let schedule = j.schedule()?;
    if schedule == Schedule::KeepAlive {
        return Ok(None);
    }
    let mut s = comment_block(j);
    s.push_str(&format!("#\n# Starts {}.service; enable the timer, not the service.\n", j.unit()));
    s.push_str(&format!("\n[Unit]\nDescription=Start: {}\n\n[Timer]\n", j.description));
    match schedule {
        Schedule::Interval(n) => {
            let boot = if j.run_at_load { 60.min(n) } else { n };
            s.push_str(&format!("OnBootSec={boot}s\nOnUnitActiveSec={n}s\n"));
            s.push_str(if n <= 60 { "AccuracySec=5s\n" } else { "AccuracySec=1min\n" });
        }
        Schedule::Calendar(c) => {
            for a in &c {
                match a.hour {
                    Some(h) => s.push_str(&format!("OnCalendar=*-*-* {h:02}:{:02}:00 __TZ__\n", a.minute)),
                    None => s.push_str(&format!("OnCalendar=*-*-* *:{:02}:00 __TZ__\n", a.minute)),
                }
            }
            s.push_str(&format!("AccuracySec=1min\nPersistent={}\n", j.persistent));
        }
        Schedule::KeepAlive => unreachable!(),
    }
    s.push_str("\n[Install]\nWantedBy=timers.target\n");
    Ok(Some(s))
}

/// A difference between the manifest and the checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drift {
    Missing(PathBuf),
    Differs(PathBuf),
    /// A generated template whose job is gone from the manifest.
    Stale(PathBuf),
}

impl std::fmt::Display for Drift {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Drift::Missing(p) => write!(f, "missing: {}", p.display()),
            Drift::Differs(p) => write!(f, "differs from tools/jobs.toml: {}", p.display()),
            Drift::Stale(p) => write!(f, "generated but no longer in tools/jobs.toml: {}", p.display()),
        }
    }
}

fn generated_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for dir in ["tools/launchd", "tools/systemd"] {
        let Ok(entries) = std::fs::read_dir(root.join(dir)) else { continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if !p.to_string_lossy().ends_with(".example") {
                continue;
            }
            if std::fs::read_to_string(&p).is_ok_and(|t| t.contains(GENERATED)) {
                out.push(PathBuf::from(dir).join(e.file_name()));
            }
        }
    }
    Ok(out)
}

pub fn check(root: &Path, m: &Manifest) -> Result<Vec<Drift>> {
    let want = m.render_all()?;
    let mut drift = Vec::new();
    for (rel, text) in &want {
        match std::fs::read_to_string(root.join(rel)) {
            Ok(have) if &have == text => {}
            Ok(_) => drift.push(Drift::Differs(rel.clone())),
            Err(_) => drift.push(Drift::Missing(rel.clone())),
        }
    }
    for rel in generated_files(root)? {
        if !want.contains_key(&rel) {
            drift.push(Drift::Stale(rel));
        }
    }
    Ok(drift)
}

/// Write every template; remove generated templates whose job is gone.
/// Returns the paths written or removed.
pub fn write(root: &Path, m: &Manifest) -> Result<Vec<String>> {
    let mut changed = Vec::new();
    for d in check(root, m)? {
        match d {
            Drift::Stale(rel) => {
                std::fs::remove_file(root.join(&rel))?;
                changed.push(format!("removed {}", rel.display()));
            }
            Drift::Missing(_) | Drift::Differs(_) => {}
        }
    }
    for (rel, text) in m.render_all()? {
        let path = root.join(&rel);
        if std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
            continue;
        }
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::write(&path, text)?;
        changed.push(format!("wrote {}", rel.display()));
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-049 S6: the generator refuses a job without `swarm`, with an
    /// unknown kind, and a control job that starts, runs and ends without
    /// running the binary directly; the generated list equals the
    /// manifest's control jobs.
    #[test]
    fn the_swarm_key_is_required_and_the_control_list_is_generated() {
        let job = |extra: &str| {
            format!("[[job]]\nname = \"x\"\ndescription = \"d\"\n{extra}\nlog = \"x.log\"\ninterval = 60\n")
        };
        let e = Manifest::parse(&job("command = [\"{bin}\", \"x\"]")).unwrap_err();
        assert!(format!("{e:#}").contains("give swarm = \"control\" or \"every-node\""), "{e:#}");
        let e = Manifest::parse(&job("swarm = \"primary\"\ncommand = [\"{bin}\", \"x\"]")).unwrap_err();
        assert!(format!("{e:#}").contains("swarm = \"primary\""), "{e:#}");
        let e = Manifest::parse(&job("swarm = \"control\"\nshell = \"exec true\"")).unwrap_err();
        assert!(format!("{e:#}").contains("a control job that starts, runs and ends runs"), "{e:#}");
        let m = Manifest::parse(&job("swarm = \"control\"\ncommand = [\"{bin}\", \"x\", \"run\"]",
        )).unwrap();
        assert_eq!(m.control_job_commands(), vec![vec!["x".to_string(), "run".to_string()]]);
        assert!(m.control_jobs_rs().contains("&[\"x\", \"run\"]"));
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let real = Manifest::load(&root).unwrap();
        let listed: Vec<Vec<String>> = real.job.iter().filter(|j| j.swarm.as_deref() == Some("control") && !j.keep_alive).map(|j| j.command.clone().unwrap()[1..].to_vec()).collect();
        let mut listed = listed;
        listed.sort();
        assert_eq!(real.control_job_commands(), listed);
        assert!(real.job.iter().all(|j| j.swarm.is_some()));
    }

    fn repo() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
    }

    /// F-L (takeover acceptance preparation): one path for the window
    /// supervisor. The minute job never supervises in its own process: it
    /// starts the supervisor in the background and ends at once (marker
    /// `supervisor-detached`), so the timer keeps firing through a window
    /// and each run that finds the running supervisor writes the jobs beat.
    /// The background process outlives the job: `KillMode=process` on
    /// systemd, `AbandonProcessGroup` on launchd.
    #[test]
    fn f_l_the_supervisor_job_never_supervises_in_its_own_process() {
        let m = Manifest::load(&repo()).unwrap();
        let j = m.job.iter().find(|j| j.name == "generations-supervisor").unwrap();
        let shell = j.command.as_ref().unwrap().join(" ");
        assert!(shell.contains(": supervisor-detached;"), "{shell}");
        assert!(shell.contains("--dir \"$dir\" & pid=$!") && !shell.contains("exec \"$sup\""), "{shell}");
        assert!(j.systemd_service.iter().any(|l| l == "KillMode=process"));
        assert!(j.launchd_abandon_process_group);
        assert!(plist(j).unwrap().contains("<key>AbandonProcessGroup</key>\n    <true/>"));
        // Review of the fixes: the job's own command, run as the service
        // manager runs it, with a supervisor that runs for a long time: the
        // job ends at once and the supervisor goes on. With the supervisor
        // in the job's own process (before dc1aa93) the job waited for it.
        let t = tempfile::tempdir().unwrap();
        let (root, dir) = (t.path().join("root"), t.path().join("gens"));
        std::fs::create_dir_all(root.join("memory")).unwrap();
        std::fs::create_dir_all(dir.join("supervisor")).unwrap();
        std::fs::write(root.join("memory/generations-location"), dir.to_str().unwrap()).unwrap();
        let started = dir.join("started");
        let sup = dir.join("supervisor/nucleus");
        std::fs::write(&sup, format!("#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n", started.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sup, std::fs::Permissions::from_mode(0o755)).unwrap();
        let argv: Vec<String> = j.command.clone().unwrap().iter().map(|a| a.replace("{root}", root.to_str().unwrap())).collect();
        let t0 = std::time::Instant::now();
        let status = std::process::Command::new(&argv[0]).args(&argv[1..]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap();
        assert!(status.success());
        assert!(t0.elapsed() < std::time::Duration::from_secs(10), "the job ended at once: {:?}", t0.elapsed());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !started.exists() {
            assert!(std::time::Instant::now() < deadline, "the supervisor started in the background");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let pid = std::fs::read_to_string(&started).unwrap().trim().to_string();
        assert!(std::process::Command::new("kill").arg("-0").arg(&pid).status().unwrap().success(), "the supervisor outlives the job");
        let _ = std::process::Command::new("kill").arg(&pid).status();
    }

    /// Finding 5 after the acceptance on the final build: the job exited 0
    /// when the background supervisor failed to start. It exits with the
    /// supervisor's status and the cause; nothing then writes a progress
    /// mark or the jobs beat, so the beat goes stale. A supervisor that ends
    /// at once with 0 (no window; another one runs) still exits 0.
    #[test]
    fn f5_the_supervisor_job_exits_non_zero_when_the_supervisor_fails_to_start() {
        use std::os::unix::fs::PermissionsExt;
        let m = Manifest::load(&repo()).unwrap();
        let j = m.job.iter().find(|j| j.name == "generations-supervisor").unwrap();
        let t = tempfile::tempdir().unwrap();
        let (root, dir) = (t.path().join("root"), t.path().join("gens"));
        std::fs::create_dir_all(root.join("memory/swarm/beats")).unwrap();
        std::fs::create_dir_all(dir.join("supervisor")).unwrap();
        std::fs::write(root.join("memory/generations-location"), dir.to_str().unwrap()).unwrap();
        let sup = dir.join("supervisor/nucleus");
        let argv: Vec<String> = j.command.clone().unwrap().iter().map(|a| a.replace("{root}", root.to_str().unwrap())).collect();
        let run = || std::process::Command::new(&argv[0]).args(&argv[1..]).stdin(std::process::Stdio::null()).output().unwrap();
        // A binary the system cannot start (no interpreter line, not ELF).
        std::fs::write(&sup, b"\x00\x01 not a program").unwrap();
        std::fs::set_permissions(&sup, std::fs::Permissions::from_mode(0o755)).unwrap();
        let o = run();
        assert!(!o.status.success(), "a supervisor that cannot start fails the job: {o:?}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("did not start or ended at once with status") && err.contains("jobs beat goes stale"), "{err}");
        // One that fails at once with its own error.
        std::fs::write(&sup, "#!/bin/sh\necho 'supervise: the lock cannot be taken' >&2\nexit 3\n").unwrap();
        let o = run();
        assert_eq!(o.status.code(), Some(3), "{o:?}");
        assert!(!root.join("memory/generations-supervisor.progress").exists() && !root.join("memory/swarm/beats/generations").exists(),
            "no progress mark and no beat: the beat goes stale");
        // No window (or another supervisor runs): it ends at once with 0.
        std::fs::write(&sup, "#!/bin/sh\nexit 0\n").unwrap();
        assert!(run().status.success());
    }

    /// F-S after the third upgrade: when the supervisor binary fails (here a
    /// fake older binary that refuses nucleus.toml with "unknown field", as
    /// a build before the fix does) or is missing, the job asks the
    /// installed build (`target/release/nucleus generations
    /// beat-without-supervisor`); its answer decides whether the beat goes
    /// stale. The installed build is a fake that records its arguments.
    #[test]
    fn fs_the_supervisor_job_asks_the_installed_build_after_a_refusal() {
        use std::os::unix::fs::PermissionsExt;
        let m = Manifest::load(&repo()).unwrap();
        let j = m.job.iter().find(|j| j.name == "generations-supervisor").unwrap();
        let t = tempfile::tempdir().unwrap();
        let (root, dir) = (t.path().join("root"), t.path().join("gens"));
        std::fs::create_dir_all(root.join("target/release")).unwrap();
        std::fs::create_dir_all(dir.join("supervisor")).unwrap();
        std::fs::create_dir_all(root.join("memory")).unwrap();
        std::fs::write(root.join("memory/generations-location"), dir.to_str().unwrap()).unwrap();
        let exe = |p: &std::path::Path, text: &str| {
            std::fs::write(p, text).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let (sup, cur, args) = (dir.join("supervisor/nucleus"), root.join("target/release/nucleus"), t.path().join("args"));
        let argv: Vec<String> = j.command.clone().unwrap().iter().map(|a| a.replace("{root}", root.to_str().unwrap())).collect();
        let run = || std::process::Command::new(&argv[0]).args(&argv[1..]).stdin(std::process::Stdio::null()).output().unwrap();
        exe(&sup, "#!/bin/sh\necho 'Error: loading nucleus.toml: unknown field `clone_failing_after`, expected one of `enabled`' >&2\nexit 1\n");
        // The installed build wrote the beat: the job keeps the supervisor's status, says nothing of a stale beat.
        exe(&cur, &format!("#!/bin/sh\necho \"$@\" > {}\necho 'generations-supervisor: ... the installed build wrote the jobs beat' >&2\nexit 0\n", args.display()));
        let o = run();
        assert_eq!(o.status.code(), Some(1), "{o:?}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.contains("ended at once with status 1") && !err.contains("jobs beat goes stale"), "{err}");
        // M2: the installed build reads the recorded directory itself.
        assert_eq!(std::fs::read_to_string(&args).unwrap().trim(), format!("generations beat-without-supervisor --root {}", root.display()));
        // L4 (review after the acceptance): a refusal that takes longer than
        // a second (a slow start) is still handled.
        std::fs::remove_file(&args).ok();
        exe(&sup, "#!/bin/sh\nsleep 2\necho 'Error: loading nucleus.toml: unknown field `clone_failing_after`' >&2\nexit 1\n");
        let o = run();
        assert_eq!(o.status.code(), Some(1), "{o:?}");
        assert!(std::fs::read_to_string(&args).is_ok_and(|a| a.starts_with("generations beat-without-supervisor")), "the slow refusal is handled: {o:?}");
        exe(&sup, "#!/bin/sh\necho 'Error: loading nucleus.toml: unknown field `clone_failing_after`, expected one of `enabled`' >&2\nexit 1\n");
        // It refused (inside a window, or another failure): the beat goes stale.
        exe(&cur, "#!/bin/sh\nexit 1\n");
        let err = String::from_utf8_lossy(&run().stderr).into_owned();
        assert!(err.contains("jobs beat goes stale"), "{err}");
        // A missing supervisor binary: the installed build is asked, the job exits 0.
        std::fs::remove_file(&sup).unwrap();
        std::fs::remove_file(&args).ok();
        exe(&cur, &format!("#!/bin/sh\necho \"$@\" > {}\nexit 0\n", args.display()));
        assert!(run().status.success());
        assert!(std::fs::read_to_string(&args).unwrap().starts_with("generations beat-without-supervisor"));
    }

    /// The committed templates are exactly what the manifest generates.
    #[test]
    fn committed_templates_match_the_manifest() {
        let root = repo();
        let m = Manifest::load(&root).unwrap();
        let drift = check(&root, &m).unwrap();
        assert!(
            drift.is_empty(),
            "templates drifted from tools/jobs.toml (run `nucleus deploy units write`):\n{}",
            drift.iter().map(|d| d.to_string()).collect::<Vec<_>>().join("\n")
        );
    }

    /// No template names a fixed checkout folder: the workspace is the
    /// installer's checkout (`__WORKSPACE_ROOT__`), wherever it is.
    #[test]
    fn templates_name_the_workspace_only_through_its_placeholder() {
        let m = Manifest::load(&repo()).unwrap();
        for (rel, text) in m.render_all().unwrap() {
            assert!(!text.contains("Development"), "{} names a fixed checkout folder", rel.display());
            if rel.starts_with("tools/") && !rel.to_string_lossy().ends_with(".timer.example") {
                assert!(text.contains(ROOT), "{} does not use {ROOT}", rel.display());
            }
        }
    }

    /// First real run (2026-11-22) and its review (M3): the work tick
    /// starts task workers, which on Linux run in their own transient scope
    /// (`tasks::worker_scope`), so the tick's unit keeps systemd's default
    /// kill mode: the tick's own children (git, gh, the test run) end with
    /// it, at its end and at a stop. A job that runs `work tick` never sets
    /// `KillMode=process`.
    #[test]
    fn the_work_tick_ends_its_own_children_with_it() {
        let m = Manifest::load(&repo()).unwrap();
        let all = m.render_all().unwrap();
        let mut seen = 0;
        for j in &m.job {
            let starts_workers = j.command.as_deref().is_some_and(|c| c[1..] == ["work".to_string(), "tick".to_string()]);
            if !starts_workers {
                continue;
            }
            seen += 1;
            let unit = &all[&PathBuf::from(format!("tools/systemd/nucleus-{}.service.example", j.name))];
            assert!(!unit.lines().any(|l| l.starts_with("KillMode=")), "{} must keep the default kill mode:\n{unit}", j.name);
        }
        assert_eq!(seen, 1, "the work tick is in the manifest");
    }

    /// Every job that launchd runs has a systemd unit, and the reverse.
    #[test]
    fn every_job_exists_on_both_platforms() {
        let m = Manifest::load(&repo()).unwrap();
        for j in &m.job {
            assert!(j.launchd && j.systemd, "{} is missing a platform", j.name);
        }
        let launchd: Vec<String> = std::fs::read_dir(repo().join("tools/launchd"))
            .unwrap()
            .flatten()
            .filter_map(|e| {
                e.file_name().to_string_lossy().strip_suffix(".plist.example").map(str::to_string)
            })
            .collect();
        for name in launchd {
            assert!(m.job(&name).is_some(), "tools/launchd/{name}.plist.example is not generated from tools/jobs.toml");
        }
    }

    const ONE: &str = r#"
[[job]]
name = "tick"
description = "A tick"
swarm = "every-node"
command = ["{bin}", "reminders", "due"]
interval = 60
log = "tick.log"

[[job]]
name = "bot"
description = "A bot"
swarm = "every-node"
shell = "cd {root}/x && exec npm start"
claude = true
keep_alive = true
run_at_load = true
throttle = 15
log = "bot.log"

[[job]]
name = "daily"
description = "Daily"
swarm = "every-node"
command = ["/bin/sh", "-c", "a=\"$HOME\"; echo 100%"]
calendar = [{ hour = 4, minute = 30 }, { minute = 15 }]
log = "daily.log"
"#;

    #[test]
    fn renders_both_platforms_from_one_entry() {
        let m = Manifest::parse(ONE).unwrap();
        let all = m.render_all().unwrap();
        let p = &all[Path::new("tools/launchd/tick.plist.example")];
        assert!(p.contains("<string>__WORKSPACE_ROOT__/target/release/nucleus</string>"));
        assert!(p.contains("<key>StartInterval</key>\n    <integer>60</integer>"));
        let u = &all[Path::new("tools/systemd/nucleus-tick.service.example")];
        assert!(u.contains("ExecStart=__WORKSPACE_ROOT__/target/release/nucleus reminders due"));
        assert!(u.contains("Type=oneshot"));
        let t = &all[Path::new("tools/systemd/nucleus-tick.timer.example")];
        assert!(t.contains("OnUnitActiveSec=60s"));

        let bot = &all[Path::new("tools/launchd/bot.plist.example")];
        assert!(bot.contains("<string>/bin/zsh</string>"));
        assert!(bot.contains("&amp;&amp; exec npm start"), "XML-escaped");
        assert!(bot.contains("<key>KeepAlive</key>"));
        let bu = &all[Path::new("tools/systemd/nucleus-bot.service.example")];
        assert!(bu.contains("ExecStart=/bin/bash -lc \"cd __WORKSPACE_ROOT__/x && exec npm start\""));
        assert!(bu.contains("Restart=always\nRestartSec=15"));
        assert!(bu.contains("WantedBy=default.target"));
        assert!(!all.contains_key(Path::new("tools/systemd/nucleus-bot.timer.example")));

        let du = &all[Path::new("tools/systemd/nucleus-daily.service.example")];
        assert!(du.contains(r#""a=\"$$HOME\"; echo 100%%""#), "{du}");
        let dt = &all[Path::new("tools/systemd/nucleus-daily.timer.example")];
        assert!(dt.contains("OnCalendar=*-*-* 04:30:00 __TZ__\nOnCalendar=*-*-* *:15:00 __TZ__\n"));
        assert!(dt.contains("Persistent=true"));
        let mut once = m.job.iter().find(|j| j.name == "daily").unwrap().clone();
        once.persistent = false;
        assert!(timer(&once).unwrap().unwrap().contains("Persistent=false"), "review L11");
        let dp = &all[Path::new("tools/launchd/daily.plist.example")];
        assert!(dp.contains("<dict><key>Hour</key><integer>4</integer><key>Minute</key><integer>30</integer></dict>"));
        assert!(dp.contains("<dict><key>Minute</key><integer>15</integer></dict>"));
    }

    #[test]
    fn refuses_bad_entries() {
        let bad = |extra: &str| {
            Manifest::parse(&format!("[[job]]\nname = \"x\"\ndescription = \"d\"\nlog = \"x.log\"\n{extra}")).is_err()
        };
        assert!(bad("swarm = \"every-node\"\ncommand = [\"a\"]"), "no schedule");
        assert!(bad("swarm = \"every-node\"\ncommand = [\"a\"]\ninterval = 60\nkeep_alive = true"), "two schedules");
        assert!(bad("swarm = \"every-node\"\ninterval = 60"), "no command");
        assert!(bad("swarm = \"every-node\"\ncommand = [\"a\"]\nshell = \"b\"\ninterval = 60"), "both");
        assert!(bad("swarm = \"every-node\"\ncommand = [\"a\"]\ninterval = 60\nnotes = \"a -- b\""), "XML comment");
        assert!(bad("swarm = \"every-node\"\ncommand = [\"a\"]\ninterval = 60\nbogus = 1"), "unknown key");
        assert!(!bad(
            "swarm = \"every-node\"\ncommand = [\"a\"]\ninterval = 60"
        ));
        assert!(!bad(
            "swarm = \"every-node\"\ncommand = [\"/opt/x/nucleus\", \"node\"]\ninterval = 60"
        ));
    }

    #[test]
    fn check_reports_missing_differing_and_stale_and_write_fixes_them() {
        let t = tempfile::tempdir().unwrap();
        let m = Manifest::parse(ONE).unwrap();
        write(t.path(), &m).unwrap();
        assert!(check(t.path(), &m).unwrap().is_empty());
        std::fs::write(t.path().join("tools/systemd/nucleus-tick.service.example"), "edited by hand",
        ).unwrap();
        std::fs::remove_file(t.path().join("tools/launchd/bot.plist.example")).unwrap();
        let stale = format!("# {GENERATED}\n");
        std::fs::write(t.path().join("tools/systemd/nucleus-gone.service.example"), stale,
        ).unwrap();
        // A hand-written template there is not the generator's.
        std::fs::write(t.path().join("tools/systemd/backup-offsite.toml.example"), "hand",
        ).unwrap();
        let d = check(t.path(), &m).unwrap();
        assert!(d.contains(&Drift::Differs("tools/systemd/nucleus-tick.service.example".into())));
        assert!(d.contains(&Drift::Missing("tools/launchd/bot.plist.example".into())));
        assert!(d.contains(&Drift::Stale("tools/systemd/nucleus-gone.service.example".into())));
        assert_eq!(d.len(), 3);
        write(t.path(), &m).unwrap();
        assert!(check(t.path(), &m).unwrap().is_empty());
        assert!(t.path().join("tools/systemd/backup-offsite.toml.example").exists());
    }

    #[test]
    fn systemd_words() {
        assert_eq!(systemd_word("/usr/bin/x"), "/usr/bin/x");
        assert_eq!(systemd_word("a b"), "\"a b\"");
        assert_eq!(systemd_word("$x%"), "\"$$x%%\"");
        assert_eq!(systemd_word("q\"\\"), "\"q\\\"\\\\\"");
    }
}
