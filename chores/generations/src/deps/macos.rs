//! The macOS implementations (ADR-030, ADR-043): the code signature check
//! [`Codesign`], the launchd jobs [`LaunchdServices`] and the boot time from
//! `kern.boottime`.

use super::{MAC_CHECKPOINT_JOBS, NOT_WRITERS, ServiceState, Services, Verifier};
use crate::store::{self, Layout};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The time of the last boot (`kern.boottime`), as text.
pub fn boot_time() -> Result<String> {
    let mut tv: libc::timeval = libc::timeval { tv_sec: 0, tv_usec: 0 };
    let mut len = std::mem::size_of::<libc::timeval>();
    let name = std::ffi::CString::new("kern.boottime")?;
    // SAFETY: sysctlbyname fills `tv` (its size is passed in `len`).
    let rc = unsafe { libc::sysctlbyname(name.as_ptr(), &mut tv as *mut _ as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("sysctl kern.boottime");
    }
    Ok(format!("{}.{:06}", tv.tv_sec, tv.tv_usec))
}

// ── code signing ───────────────────────────────────────────────────────────

/// `codesign --verify --strict` plus the designated requirement that the
/// Full Disk Access grant is tied to (ADR-030): the code identifier and the
/// hash of the leaf certificate, not only the certificate's common name
/// (review M8).
///
/// The expected requirement is `NUCLEUS_CODESIGN_REQUIREMENT` when set,
/// else the one pinned in `<dir>/signing.json`. The first verification pins
/// the requirement of the installed binary (the one the grant was given
/// to) when it has the expected identifier and a certificate leaf hash, else
/// the requirement of the first verified build.
pub struct Codesign {
    pub authority: String,
    pub identifier: String,
    pub requirement: Option<String>,
    pub pin: PathBuf,
    pub installed: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SigningPin {
    pub format: u32,
    pub requirement: String,
    pub pinned_at: String,
    pub from: String,
}

impl Codesign {
    pub fn from_env(l: &Layout) -> Self {
        Self {
            authority: std::env::var("NUCLEUS_CODESIGN_CN").unwrap_or_else(|_| "Nucleus Code Signing".to_string()),
            identifier: std::env::var("NUCLEUS_CODESIGN_ID").unwrap_or_else(|_| "dev.nucleus".to_string()),
            requirement: std::env::var("NUCLEUS_CODESIGN_REQUIREMENT").ok().filter(|r| !r.trim().is_empty()),
            pin: l.signing_pin(),
            installed: l.installed_bin(),
        }
    }

    fn expected(&self, candidate_dr: &str) -> Result<String> {
        if let Some(r) = &self.requirement {
            return Ok(r.clone());
        }
        if let Some(p) = store::read_json::<SigningPin>(&self.pin)? {
            return Ok(p.requirement);
        }
        let (requirement, from) = match designated_requirement(&self.installed) {
            Ok(dr) if check_requirement_shape(&dr, &self.identifier).is_ok() => (dr, self.installed.display().to_string()),
            _ => (candidate_dr.to_string(), "the first verified build".to_string()),
        };
        store::write_json(&self.pin, &SigningPin { format: store::FORMAT, requirement: requirement.clone(), pinned_at: store::now(), from })?;
        Ok(requirement)
    }
}

/// The designated requirement of a signed file (`codesign -d -r-`).
pub fn designated_requirement(path: &Path) -> Result<String> {
    let out = Command::new("codesign").args(["-d", "-r-"]).arg(path).output()?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    parse_designated(&text).ok_or_else(|| anyhow!("{} has no designated requirement", path.display()))
}

pub fn parse_designated(text: &str) -> Option<String> {
    text.lines().find_map(|l| l.trim().strip_prefix("designated => ")).map(|s| s.trim().to_string())
}

/// A requirement the grant can rely on names the code identifier and the
/// leaf certificate's hash.
pub fn check_requirement_shape(dr: &str, identifier: &str) -> Result<()> {
    if !dr.contains(&format!("identifier \"{identifier}\"")) && !dr.contains(&format!("identifier {identifier} ")) {
        bail!("the designated requirement `{dr}` does not name the code identifier {identifier:?}");
    }
    if !dr.contains("certificate leaf = H\"") {
        bail!("the designated requirement `{dr}` does not pin the leaf certificate hash");
    }
    Ok(())
}

/// `codesign --verify --strict -R=<requirement>`.
pub fn verify_requirement(path: &Path, requirement: &str) -> Result<()> {
    let out = Command::new("codesign").args(["--verify", "--strict"]).arg(format!("-R={requirement}")).arg(path).output()?;
    if !out.status.success() {
        bail!(
            "{} does not satisfy the requirement its Full Disk Access grant is tied to ({requirement}): {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

impl Verifier for Codesign {
    fn verify(&self, path: &Path) -> Result<()> {
        let ok = Command::new("codesign").args(["--verify", "--strict"]).arg(path).status()?.success();
        if !ok {
            bail!("{} fails signature verification", path.display());
        }
        let out = Command::new("codesign").arg("-dvvv").arg(path).output()?;
        let text = String::from_utf8_lossy(&out.stderr);
        let auth = text.lines().find_map(|l| l.strip_prefix("Authority=")).unwrap_or("adhoc");
        if auth != self.authority {
            bail!("{} is signed by '{auth}', expected '{}': its Full Disk Access grant does not apply", path.display(), self.authority);
        }
        let dr = designated_requirement(path)?;
        check_requirement_shape(&dr, &self.identifier).with_context(|| format!("{}", path.display()))?;
        verify_requirement(path, &self.expected(&dr)?)
    }
}

// ── services ───────────────────────────────────────────────────────────────

/// The launchd jobs in `~/Library/LaunchAgents/<prefix>.*.plist` that have a
/// template in `tools/launchd/` (Nucleus's own jobs, as
/// `tools/launchd/check.sh` selects them).
pub struct LaunchdServices {
    pub agents_dir: PathBuf,
    pub templates_dir: PathBuf,
    pub prefix: String,
    /// How long a stop waits for the jobs to unload.
    pub stop_timeout: Duration,
    checkpoint_scope: bool,
}

impl LaunchdServices {
    pub fn for_checkpoint(root: &Path, agents: &Path, prefix: &str) -> Self {
        Self {
            agents_dir: agents.to_owned(),
            templates_dir: root.join("tools/launchd"),
            prefix: prefix.to_owned(),
            stop_timeout: Duration::from_secs(60),
            checkpoint_scope: true,
        }
    }

    fn checkpoint_service(&self, label: &str) -> bool {
        label.strip_prefix(&format!("{}.", self.prefix))
            .is_some_and(|service| MAC_CHECKPOINT_JOBS.contains(&service))
    }

    pub fn from_env(root: &Path, stop_timeout: Duration) -> Result<Self> {
        let home = std::env::var("HOME").context("HOME is not set")?;
        Ok(Self {
            agents_dir: Path::new(&home).join("Library/LaunchAgents"),
            templates_dir: root.join("tools/launchd"),
            // The instance's own prefix (fix round M1): its settings
            // through the one function every name comes from, never this
            // process's environment alone.
            prefix: super::instance_names(root, nucleus_core::instance_names::Os::Macos)?.prefix,
            stop_timeout,
            checkpoint_scope: false,
        })
    }

    fn domain() -> String {
        format!("gui/{}", unsafe { libc::getuid() })
    }

    pub fn disabled_overrides(prefix: &str) -> Result<std::collections::BTreeMap<String, bool>> {
        let result = Command::new("launchctl").args(["print-disabled", &Self::domain()]).output()?;
        if !result.status.success() {
            bail!("cannot inspect launchd disabled overrides: {}", String::from_utf8_lossy(&result.stderr).trim());
        }
        let text = String::from_utf8(result.stdout)?;
        let mut overrides = std::collections::BTreeMap::new();
        for service in MAC_CHECKPOINT_JOBS {
            let label = format!("{prefix}.{service}");
            let start = format!("\"{label}\" => ");
            if let Some(value) = text.lines().find_map(|line| line.trim().strip_prefix(&start)) {
                let disabled = match value {
                    "disabled" | "true" => true,
                    "enabled" | "false" => false,
                    _ => bail!("unrecognized launchd disabled override for {label}: {value}"),
                };
                overrides.insert(label, disabled);
            }
        }
        Ok(overrides)
    }

    /// (label, plist as JSON) of every Nucleus job.
    fn jobs(&self) -> Result<Vec<(String, serde_json::Value)>> {
        let mut out = Vec::new();
        let entries = match std::fs::read_dir(&self.agents_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for e in entries {
            let path = e?.path();
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let Some(service) = name.strip_prefix(&format!("{}.", self.prefix)).and_then(|n| n.strip_suffix(".plist")) else { continue };
            if !self.templates_dir.join(format!("{service}.plist.example")).exists() {
                continue;
            }
            let out_json = Command::new("plutil").args(["-convert", "json", "-o", "-"]).arg(&path).output()?;
            if !out_json.status.success() {
                bail!("{name}: plutil failed");
            }
            let v: serde_json::Value = serde_json::from_slice(&out_json.stdout).with_context(|| format!("{name}: not a plist"))?;
            out.push((format!("{}.{service}", self.prefix), v));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn service_of<'a>(&self, label: &'a str) -> &'a str {
        label.strip_prefix(&format!("{}.", self.prefix)).unwrap_or(label)
    }

    /// Refuse a label that is not a job of this instance: `<prefix>.<job>`
    /// with a template `tools/launchd/<job>.plist.example` (fix round H2).
    pub fn check_own(&self, labels: &[String]) -> Result<()> {
        for label in labels {
            let own = label
                .strip_prefix(&format!("{}.", self.prefix))
                .is_some_and(|job| !job.is_empty() && self.templates_dir.join(format!("{job}.plist.example")).exists());
            if !(own || self.checkpoint_scope && self.checkpoint_service(label)) {
                bail!("{label} is not a job of this instance (prefix {}): nothing was stopped or started", self.prefix);
            }
        }
        Ok(())
    }

    fn print(label: &str) -> Option<String> {
        let out = Command::new("launchctl").args(["print", &format!("{}/{label}", Self::domain())]).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn inspect(label: &str) -> Result<Option<String>> {
        let out = Command::new("launchctl").args(["print", &format!("{}/{label}", Self::domain())]).output()?;
        if out.status.success() {
            return Ok(Some(String::from_utf8(out.stdout)?));
        }
        let error = String::from_utf8_lossy(&out.stderr);
        if out.status.code() == Some(113) && error.contains(&format!("Could not find service \"{label}\"")) {
            return Ok(None);
        }
        bail!("cannot inspect launchd job {label}: {}", error.trim());
    }

    fn check_definition(label: &str, path: &Path, loaded: &str) -> Result<()> {
        use std::io::Write;
        use std::process::Stdio;
        if !std::fs::symlink_metadata(path)?.file_type().is_file() {
            bail!("loaded job {label} does not identify a regular file: {}", path.display());
        }
        let mut child = Command::new("/usr/bin/python3")
            .args(["-c", include_str!("../../../../tools/launchd/compare-loaded.py"), label])
            .arg(path).stdin(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        child.stdin.take().context("launchd comparison has no input pipe")?.write_all(loaded.as_bytes())?;
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }
}

/// The program a job runs.
fn program_of(plist: &serde_json::Value) -> Option<&str> {
    plist
        .get("ProgramArguments")
        .and_then(|a| a.as_array())
        .and_then(|a| a.first())
        .and_then(|p| p.as_str())
        .or_else(|| plist.get("Program").and_then(|p| p.as_str()))
}

fn keeps_alive(plist: &serde_json::Value) -> bool {
    match plist.get("KeepAlive") {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Object(_)) => true,
        _ => false,
    }
}

/// From a plist converted to JSON: the label, when the job runs
/// `installed_bin` with KeepAlive (a resident process of the old file). Jobs
/// started by an interval run the file at the path anew on every run and
/// are not restarted.
pub fn resident_label(plist: &serde_json::Value, installed_bin: &Path) -> Option<String> {
    let label = plist.get("Label")?.as_str()?;
    if Path::new(program_of(plist)?) != installed_bin {
        return None;
    }
    keeps_alive(plist).then(|| label.to_string())
}

/// The fields of `launchctl print <job>` the health check reads.
pub fn parse_print(label: &str, resident: bool, text: &str) -> ServiceState {
    let field = |k: &str| {
        text.lines().find_map(|l| {
            let l = l.trim();
            l.strip_prefix(&format!("{k} = ")).map(|v| v.trim().to_string())
        })
    };
    let pid = field("pid").and_then(|v| v.parse().ok());
    let runs = field("runs").and_then(|v| v.parse().ok()).unwrap_or(0);
    let last_exit = field("last exit code").and_then(|v| {
        if v.starts_with("(never exited)") {
            None
        } else {
            v.split_whitespace().next().and_then(|n| n.parse().ok()).or(Some(-1))
        }
    });
    ServiceState { label: label.to_string(), resident, loaded: true, pid, runs, last_exit }
}

impl Services for LaunchdServices {
    fn supervisor_job_text(&self) -> Option<String> {
        std::fs::read_to_string(self.agents_dir.join(format!("{}.generations-supervisor.plist", self.prefix))).ok()
    }

    fn restart(&self, installed_bin: &Path) -> Result<Vec<String>> {
        let mut restarted = Vec::new();
        let mut errors = Vec::new();
        for (_, v) in self.jobs()? {
            if let Some(label) = resident_label(&v, installed_bin) {
                // A job that is not loaded (disabled on purpose, ADR-047
                // review H4) stays down.
                if Self::print(&label).is_none() {
                    continue;
                }
                let target = format!("{}/{label}", Self::domain());
                let ok = Command::new("launchctl").args(["kickstart", "-k", &target]).status().map(|s| s.success()).unwrap_or(false);
                if ok { restarted.push(label) } else { errors.push(format!("{label}: kickstart -k failed")) }
            }
        }
        if !errors.is_empty() {
            bail!("restarted {:?}; failed: {}", restarted, errors.join("; "));
        }
        Ok(restarted)
    }

    fn writers(&self, _installed_bin: &Path) -> Result<Vec<String>> {
        Ok(self
            .jobs()?
            .into_iter()
            .map(|(label, _)| label)
            .filter(|label| !NOT_WRITERS.contains(&self.service_of(label)) && Self::print(label).is_some())
            .collect())
    }

    fn checkpoint_jobs(&self, _: &Path) -> Result<Vec<String>> {
        let domain = Command::new("launchctl").args(["print", &Self::domain()]).output()?;
        if !domain.status.success() {
            bail!("could not inspect the launchd GUI domain: {}", String::from_utf8_lossy(&domain.stderr).trim());
        }
        let mut labels = Vec::new();
        for service in MAC_CHECKPOINT_JOBS {
            let label = format!("{}.{service}", self.prefix);
            if let Some(report) = Self::inspect(&label)? {
                let path = self.agents_dir.join(format!("{label}.plist"));
                Self::check_definition(&label, &path, &report)?;
                labels.push(label);
            }
        }
        labels.sort();
        Ok(labels)
    }

    fn stop_writers(&self, labels: &[String]) -> Result<()> {
        self.check_own(labels)?;
        for label in labels {
            if Self::inspect(label)?.is_none() {
                continue;
            }
            let out = Command::new("launchctl").args(["bootout", &format!("{}/{label}", Self::domain())]).output()?;
            if !out.status.success() && Self::inspect(label)?.is_some() {
                bail!("launchctl bootout {label} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
        }
        let deadline = Instant::now() + self.stop_timeout;
        loop {
            let mut loaded = Vec::new();
            for label in labels {
                if Self::inspect(label)?.is_some() {
                    loaded.push(label);
                }
            }
            if loaded.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("the jobs {:?} were still loaded after {}s", loaded, self.stop_timeout.as_secs());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn start_writers(&self, labels: &[String]) -> Result<Vec<String>> {
        self.check_own(labels)?;
        let mut started = Vec::new();
        let mut errors = Vec::new();
        for label in labels {
            let plist = self.agents_dir.join(format!("{label}.plist"));
            // The operator removed the job meanwhile: nothing to start.
            if !plist.exists() {
                eprintln!("{label}: its plist was removed; not started again");
                continue;
            }
            if let Some(info) = Self::inspect(label)? {
                if self.checkpoint_scope {
                    Self::check_definition(label, &plist, &info)?;
                }
                started.push(label.clone());
                continue;
            }
            let out = Command::new("launchctl").args(["bootstrap", &Self::domain()]).arg(&plist).output()?;
            if let Some(info) = Self::inspect(label)? {
                if self.checkpoint_scope {
                    Self::check_definition(label, &plist, &info)?;
                }
                started.push(label.clone());
            } else {
                errors.push(format!("{label}: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
        }
        if !errors.is_empty() {
            bail!("started {:?}; failed: {}", started, errors.join("; "));
        }
        Ok(started)
    }

    fn health(&self, installed_bin: &Path) -> Result<Vec<ServiceState>> {
        let mut out = Vec::new();
        for (label, v) in self.jobs()? {
            if program_of(&v).map(Path::new) != Some(installed_bin) {
                continue;
            }
            let resident = keeps_alive(&v);
            out.push(match Self::print(&label) {
                Some(text) => parse_print(&label, resident, &text),
                None => ServiceState { label, resident, loaded: false, pid: None, runs: 0, last_exit: None },
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_selects_manifest_jobs_and_ignores_custom_labels() {
        let services = LaunchdServices {
            agents_dir: PathBuf::new(),
            templates_dir: PathBuf::new(),
            prefix: "rehearsal.nucleus".into(),
            stop_timeout: Duration::ZERO,
            checkpoint_scope: false,
        };
        for job in MAC_CHECKPOINT_JOBS {
            assert!(include_str!("../../../../tools/jobs.toml")
                .lines().any(|line| line == format!("name = \"{job}\"")));
            assert!(services.checkpoint_service(&format!("rehearsal.nucleus.{job}")));
            assert!(!services.checkpoint_service(&format!("dev.nucleus.{job}")));
        }
        for label in ["job-search-browser", "job-search-dashboard", "mba-quiz", "caddy"] {
            assert!(!services.checkpoint_service(&format!("rehearsal.nucleus.{label}")));
        }
    }

    #[test]
    fn only_resident_jobs_of_the_installed_binary_restart() {
        let bin = Path::new("/w/target/release/nucleus");
        let daemon = serde_json::json!({"Label": "p.dashboard", "ProgramArguments": ["/w/target/release/nucleus", "dashboard"], "KeepAlive": true});
        let tick = serde_json::json!({"Label": "p.reminders-tick", "ProgramArguments": ["/w/target/release/nucleus", "reminders", "due"], "StartInterval": 60});
        let other = serde_json::json!({"Label": "p.whatsapp", "ProgramArguments": ["/usr/bin/npm", "start"], "KeepAlive": {"SuccessfulExit": false}});
        assert_eq!(resident_label(&daemon, bin).as_deref(), Some("p.dashboard"));
        assert_eq!(resident_label(&tick, bin), None);
        assert_eq!(resident_label(&other, bin), None);
    }


    #[test]
    fn launchctl_print_fields_are_read() {
        let text = "gui/501/p.dashboard = {\n\tstate = running\n\truns = 7\n\tpid = 4242\n\tlast exit code = 1\n}";
        let s = parse_print("p.dashboard", true, text);
        assert_eq!((s.pid, s.runs, s.last_exit), (Some(4242), 7, Some(1)));
        let never = "\tstate = not running\n\truns = 0\n\tlast exit code = (never exited)\n";
        let s = parse_print("p.tick", false, never);
        assert_eq!((s.pid, s.runs, s.last_exit), (None, 0, None));
    }

    #[test]
    fn the_designated_requirement_must_pin_identifier_and_certificate() {
        let good = "identifier \"dev.nucleus\" and anchor apple generic and certificate leaf = H\"0123456789abcdef0123456789abcdef01234567\"";
        assert!(check_requirement_shape(good, "dev.nucleus").is_ok());
        let other_id = good.replace("dev.nucleus", "dev.other");
        assert!(check_requirement_shape(&other_id, "dev.nucleus").is_err(), "another code identifier");
        let cn_only = "identifier \"dev.nucleus\" and certificate leaf[subject.CN] = \"Nucleus Code Signing\"";
        assert!(check_requirement_shape(cn_only, "dev.nucleus").is_err(), "a common name is not a certificate identity");
        assert_eq!(
            parse_designated("Executable=/x\ndesignated => identifier \"a\" and certificate leaf = H\"ab\"\n").as_deref(),
            Some("identifier \"a\" and certificate leaf = H\"ab\"")
        );
    }

    #[test]
    fn a_build_with_another_identifier_fails_the_pinned_requirement() {
        // Review M8, with real codesign and ad-hoc signatures on copies of a
        // system executable in a temporary directory: the requirement check
        // tells two identifiers apart.
        let t = tempfile::tempdir().unwrap();
        let sign = |name: &str, id: &str| {
            let p = t.path().join(name);
            std::fs::copy("/usr/bin/true", &p).unwrap();
            let ok = Command::new("codesign").args(["--force", "--sign", "-", "--identifier", id]).arg(&p).status().unwrap().success();
            assert!(ok, "ad-hoc signing failed");
            p
        };
        let a = sign("a", "dev.nucleus");
        let b = sign("b", "dev.other");
        assert!(verify_requirement(&a, "identifier \"dev.nucleus\"").is_ok());
        let e = verify_requirement(&b, "identifier \"dev.nucleus\"").unwrap_err();
        assert!(format!("{e:#}").contains("Full Disk Access"), "{e:#}");
    }

    /// Fix rounds M1 and H2: the launchd prefix comes from the instance's
    /// own settings (`<root>/.env` when the process environment does not
    /// set it; an empty value counts as unset), and a label of another
    /// prefix is refused before anything is stopped or started.
    #[test]
    fn the_prefix_is_the_instances_and_a_foreign_label_is_refused() {
        if std::env::var("NUCLEUS_LAUNCHD_PREFIX").is_ok_and(|v| !v.trim().is_empty()) {
            eprintln!("skipped: NUCLEUS_LAUNCHD_PREFIX is set in this test's environment");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("ws");
        std::fs::create_dir_all(root.join("tools/launchd")).unwrap();
        std::fs::write(root.join("tools/launchd/dashboard.plist.example"), "").unwrap();
        std::fs::write(root.join(".env"), "NUCLEUS_LAUNCHD_PREFIX=test.nucleus\n").unwrap();
        let s = LaunchdServices::from_env(&root, Duration::from_secs(1)).unwrap();
        assert_eq!(s.prefix, "test.nucleus", "from the instance's .env");
        s.check_own(&["test.nucleus.dashboard".into()]).unwrap();
        let e = s.check_own(&["dev.nucleus.dashboard".into()]).unwrap_err();
        assert!(format!("{e:#}").contains("not a job of this instance"), "{e:#}");
        assert!(s.stop_writers(&["dev.nucleus.dashboard".into()]).is_err(), "refused before any launchctl call");
        assert!(s.check_own(&["test.nucleus.other".into()]).is_err(), "no template: not a job");
        std::fs::write(root.join(".env"), "NUCLEUS_LAUNCHD_PREFIX=\n").unwrap();
        assert_eq!(LaunchdServices::from_env(&root, Duration::from_secs(1)).unwrap().prefix, "dev.nucleus", "an empty value is unset");
    }
}
