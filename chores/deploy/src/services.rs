//! Stopping and starting the control plane's jobs for a move: launchd on
//! the Mac, systemd user units on Linux. The job list comes from
//! `tools/jobs.toml` (role `control`).

use crate::units::{Manifest, Schedule};
use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::process::Command;

/// Jobs the move never stops: they do not write the databases.
pub const NOT_STOPPED: &[&str] = &["generations-supervisor"];

pub trait ServiceControl {
    /// The commands `stop` runs, for the dry run.
    fn stop_commands(&self, jobs: &[String]) -> Vec<Vec<String>>;
    fn start_commands(&self, jobs: &[String]) -> Vec<Vec<String>>;
    fn stop(&self, jobs: &[String]) -> Result<()> {
        run_all(self.stop_commands(jobs), true)
    }
    fn start(&self, jobs: &[String]) -> Result<()> {
        run_all(self.start_commands(jobs), false)
    }
}

/// Run every command; a failure of a stop is tolerated (the job was not
/// loaded), the check for open files afterwards is what decides.
fn run_all(cmds: Vec<Vec<String>>, tolerate: bool) -> Result<()> {
    let mut errors = Vec::new();
    for c in cmds {
        let out = Command::new(&c[0]).args(&c[1..]).output().with_context(|| format!("running {}", c[0]))?;
        if !out.status.success() && !tolerate {
            errors.push(format!("`{}`: {}", c.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
        }
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("; "));
    }
    Ok(())
}

/// The control plane's jobs, in manifest order, with their schedule.
pub fn control_jobs(m: &Manifest) -> Vec<(String, String, Schedule)> {
    m.job
        .iter()
        .filter(|j| j.roles.iter().any(|r| r == "control") && !NOT_STOPPED.contains(&j.name.as_str()))
        .filter_map(|j| Some((j.name.clone(), j.unit(), j.schedule().ok()?)))
        .collect()
}

pub struct Launchd {
    pub launchctl: PathBuf,
    pub domain: String,
    pub prefix: String,
}

impl ServiceControl for Launchd {
    fn stop_commands(&self, jobs: &[String]) -> Vec<Vec<String>> {
        jobs.iter()
            .map(|j| vec![self.launchctl.display().to_string(), "bootout".into(), format!("{}/{}.{j}", self.domain, self.prefix)])
            .collect()
    }
    fn start_commands(&self, jobs: &[String]) -> Vec<Vec<String>> {
        let home = std::env::var("HOME").unwrap_or_default();
        jobs.iter()
            .map(|j| {
                vec![
                    self.launchctl.display().to_string(),
                    "bootstrap".into(),
                    self.domain.clone(),
                    format!("{home}/Library/LaunchAgents/{}.{j}.plist", self.prefix),
                ]
            })
            .collect()
    }
}

pub struct Systemd {
    pub systemctl: PathBuf,
    /// unit name → scheduled (has a timer).
    pub units: Vec<(String, String, bool)>,
}

impl Systemd {
    fn unit_names(&self, jobs: &[String], for_start: bool) -> Vec<String> {
        let mut out = Vec::new();
        for j in jobs {
            let Some((_, unit, timer)) = self.units.iter().find(|(n, _, _)| n == j) else { continue };
            if *timer {
                out.push(format!("{unit}.timer"));
                if !for_start {
                    out.push(format!("{unit}.service"));
                }
            } else {
                out.push(format!("{unit}.service"));
            }
        }
        out
    }
}

impl ServiceControl for Systemd {
    fn stop_commands(&self, jobs: &[String]) -> Vec<Vec<String>> {
        let units = self.unit_names(jobs, false);
        if units.is_empty() {
            return Vec::new();
        }
        let mut c = vec![self.systemctl.display().to_string(), "--user".into(), "stop".into()];
        c.extend(units);
        vec![c]
    }
    fn start_commands(&self, jobs: &[String]) -> Vec<Vec<String>> {
        let units = self.unit_names(jobs, true);
        if units.is_empty() {
            return Vec::new();
        }
        let mut c = vec![self.systemctl.display().to_string(), "--user".into(), "start".into()];
        c.extend(units);
        vec![c]
    }
}

/// The service manager of this machine, for the control plane's jobs.
pub fn for_this_machine(m: &Manifest) -> Box<dyn ServiceControl> {
    if cfg!(target_os = "macos") {
        // SAFETY: getuid never fails.
        let uid = unsafe { libc::getuid() };
        Box::new(Launchd {
            launchctl: PathBuf::from("/bin/launchctl"),
            domain: format!("gui/{uid}"),
            prefix: std::env::var("NUCLEUS_LAUNCHD_PREFIX").ok().filter(|p| !p.is_empty()).unwrap_or_else(|| "dev.nucleus".into()),
        })
    } else {
        Box::new(Systemd {
            systemctl: PathBuf::from("systemctl"),
            units: control_jobs(m).into_iter().map(|(n, u, s)| (n, u, s != Schedule::KeepAlive)).collect(),
        })
    }
}
