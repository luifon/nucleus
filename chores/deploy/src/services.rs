//! Stopping and starting the control plane's jobs for a move: launchd on
//! the Mac, systemd user units on Linux. The job list comes from
//! `tools/jobs.toml` (role `control`).
//!
//! A stop **disables** the jobs, not only stops them (review H3): a booted
//! out plist or a stopped unit would load again at the next login or boot.
//! It also stops the update window supervisor (review H1: its rollback
//! would otherwise restore snapshots on the fenced machine) and ends the
//! tmux sessions the bots and fires run in (review M1: a session could
//! still write through a script). A start enables and starts them again.

use crate::units::{Manifest, Schedule};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;


pub trait ServiceControl {
    /// The commands `stop` runs, for the dry run.
    fn stop_commands(&self, jobs: &[String]) -> Vec<Vec<String>>;
    fn start_commands(&self, jobs: &[String]) -> Vec<Vec<String>>;
    /// The jobs of `jobs` that are installed (a plist or unit file) or
    /// loaded on this machine.
    fn installed(&self, jobs: &[String]) -> Result<Vec<String>>;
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
        let out = match Command::new(&c[0]).args(&c[1..]).output() {
            Ok(o) => o,
            Err(e) if tolerate => {
                eprintln!("note: {} did not run ({e})", c[0]);
                continue;
            }
            Err(e) => return Err(e).with_context(|| format!("running {}", c[0])),
        };
        if !out.status.success() && !tolerate {
            errors.push(format!("`{}`: {}", c.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
        }
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("; "));
    }
    Ok(())
}

/// The control plane's jobs (role `control` only), in manifest order, with
/// their unit name and schedule.
pub fn control_jobs(m: &Manifest) -> Vec<(String, String, Schedule)> {
    m.job
        .iter()
        .filter(|j| j.roles.iter().any(|r| r == "control") && !j.roles.iter().any(|r| r == "node"))
        .filter_map(|j| Some((j.name.clone(), j.unit(), j.schedule().ok()?)))
        .collect()
}

/// The jobs an export stops and an import starts: every job of the
/// control role, including those that run on both roles (the update window
/// supervisor, review H1; the backup and vault sync, which hold the writers
/// lock). The node install enables the both-role jobs again.
pub fn jobs_to_stop(m: &Manifest) -> Vec<(String, String, Schedule)> {
    m.job
        .iter()
        .filter(|j| j.roles.iter().any(|r| r == "control"))
        .filter_map(|j| Some((j.name.clone(), j.unit(), j.schedule().ok()?)))
        .collect()
}

fn tmux_kills(tmux: &str) -> Vec<Vec<String>> {
    crate::moving::VENUE_SESSIONS.iter().map(|s| vec![tmux.to_string(), "kill-session".into(), "-t".into(), format!("={s}")]).collect()
}

pub struct Launchd {
    pub launchctl: PathBuf,
    pub domain: String,
    pub prefix: String,
    /// `~/Library/LaunchAgents`.
    pub agents_dir: PathBuf,
    pub tmux: String,
}

impl Launchd {
    fn label(&self, j: &str) -> String {
        format!("{}.{j}", self.prefix)
    }
}

impl ServiceControl for Launchd {
    fn stop_commands(&self, jobs: &[String]) -> Vec<Vec<String>> {
        let lc = self.launchctl.display().to_string();
        let mut v = Vec::new();
        for j in jobs {
            // `disable` persists across logins and reboots: the plist stays
            // until the node install removes it, and does not load.
            v.push(vec![lc.clone(), "disable".into(), format!("{}/{}", self.domain, self.label(j))]);
            v.push(vec![lc.clone(), "bootout".into(), format!("{}/{}", self.domain, self.label(j))]);
        }
        v.extend(tmux_kills(&self.tmux));
        v
    }
    fn start_commands(&self, jobs: &[String]) -> Vec<Vec<String>> {
        let lc = self.launchctl.display().to_string();
        let mut v = Vec::new();
        for j in jobs {
            v.push(vec![lc.clone(), "enable".into(), format!("{}/{}", self.domain, self.label(j))]);
            v.push(vec![
                lc.clone(),
                "bootstrap".into(),
                self.domain.clone(),
                self.agents_dir.join(format!("{}.plist", self.label(j))).display().to_string(),
            ]);
        }
        v
    }
    fn installed(&self, jobs: &[String]) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for j in jobs {
            let plist = self.agents_dir.join(format!("{}.plist", self.label(j)));
            let loaded = || {
                Command::new(&self.launchctl)
                    .args(["print", &format!("{}/{}", self.domain, self.label(j))])
                    .output()
                    .map(|o| o.status.success())
                    .context("running launchctl print")
            };
            if plist.exists() || loaded()? {
                out.push(j.clone());
            }
        }
        Ok(out)
    }
}

pub struct Systemd {
    pub systemctl: PathBuf,
    /// job name, unit name, scheduled (has a timer).
    pub units: Vec<(String, String, bool)>,
    /// `$XDG_CONFIG_HOME/systemd/user`.
    pub units_dir: PathBuf,
    pub tmux: String,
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
        let mut v = Vec::new();
        if !units.is_empty() {
            let mut c = vec![self.systemctl.display().to_string(), "--user".into(), "disable".into(), "--now".into()];
            c.extend(units);
            v.push(c);
        }
        v.extend(tmux_kills(&self.tmux));
        v
    }
    fn start_commands(&self, jobs: &[String]) -> Vec<Vec<String>> {
        let units = self.unit_names(jobs, true);
        if units.is_empty() {
            return Vec::new();
        }
        let mut c = vec![self.systemctl.display().to_string(), "--user".into(), "enable".into(), "--now".into()];
        c.extend(units);
        vec![c]
    }
    fn installed(&self, jobs: &[String]) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for j in jobs {
            let Some((_, unit, _)) = self.units.iter().find(|(n, _, _)| n == j) else { continue };
            let files = [self.units_dir.join(format!("{unit}.service")), self.units_dir.join(format!("{unit}.timer"))];
            let active = || -> Result<bool> {
                for u in [format!("{unit}.service"), format!("{unit}.timer")] {
                    let o = Command::new(&self.systemctl)
                        .args(["--user", "is-active", "--quiet", &u])
                        .output()
                        .context("running systemctl --user is-active")?;
                    if o.status.success() {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            if files.iter().any(|f| f.exists()) || active()? {
                out.push(j.clone());
            }
        }
        Ok(out)
    }
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

/// The service manager of this machine, for the control plane's jobs.
pub fn for_this_machine(m: &Manifest) -> Box<dyn ServiceControl> {
    let tmux = std::env::var("NUCLEUS_TMUX_BIN").ok().filter(|t| !t.is_empty()).unwrap_or_else(|| "tmux".into());
    if cfg!(target_os = "macos") {
        // SAFETY: getuid never fails.
        let uid = unsafe { libc::getuid() };
        Box::new(Launchd {
            launchctl: PathBuf::from("/bin/launchctl"),
            domain: format!("gui/{uid}"),
            prefix: std::env::var("NUCLEUS_LAUNCHD_PREFIX").ok().filter(|p| !p.is_empty()).unwrap_or_else(|| "dev.nucleus".into()),
            agents_dir: home().join("Library/LaunchAgents"),
            tmux,
        })
    } else {
        let units_dir = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|x| !x.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".config"))
            .join("systemd/user");
        Box::new(Systemd {
            systemctl: PathBuf::from("systemctl"),
            units: jobs_to_stop(m).into_iter().map(|(n, u, s)| (n, u, s != Schedule::KeepAlive)).collect(),
            units_dir,
            tmux,
        })
    }
}

/// `NUCLEUS_MACHINE_ROLE` from the environment, else from `<root>/.env`.
pub fn machine_role(root: &Path) -> Option<String> {
    if let Ok(r) = std::env::var("NUCLEUS_MACHINE_ROLE") {
        if !r.trim().is_empty() {
            return Some(r.trim().to_string());
        }
    }
    let text = std::fs::read_to_string(root.join(".env")).ok()?;
    text.lines().rev().find_map(|l| {
        let l = l.trim().strip_prefix("export ").unwrap_or(l.trim());
        let v = l.strip_prefix("NUCLEUS_MACHINE_ROLE=")?;
        let v = v.trim().trim_matches('"').trim_matches('\'');
        (!v.is_empty()).then(|| v.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> Manifest {
        Manifest::load(Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").as_path()).unwrap()
    }

    #[test]
    fn a_stop_disables_the_control_jobs_and_the_supervisor_and_ends_the_venue_sessions() {
        let m = manifest();
        let stop = jobs_to_stop(&m);
        assert!(stop.iter().any(|(n, _, _)| n == "generations-supervisor"), "review H1");
        assert!(stop.iter().any(|(n, _, _)| n == "whatsapp"));
        assert!(!stop.iter().any(|(n, _, _)| n == "node"));
        assert!(!control_jobs(&m).iter().any(|(n, _, _)| n == "backup" || n == "generations-supervisor"), "control-only");
        let names: Vec<String> = stop.iter().map(|(n, _, _)| n.clone()).collect();
        let t = tempfile::tempdir().unwrap();
        let sd = Systemd {
            systemctl: "systemctl".into(),
            units: stop.iter().map(|(n, u, s)| (n.clone(), u.clone(), *s != Schedule::KeepAlive)).collect(),
            units_dir: t.path().to_path_buf(),
            tmux: "tmux".into(),
        };
        let c = sd.stop_commands(&names);
        assert_eq!(&c[0][..4], &["systemctl", "--user", "disable", "--now"]);
        assert!(c[0].contains(&"nucleus-reminders-tick.timer".to_string()));
        assert!(c[0].contains(&"nucleus-generations-supervisor.timer".to_string()));
        assert!(c.iter().any(|c| c.join(" ") == "tmux kill-session -t =nucleus-whatsapp-dm"));
        assert_eq!(&sd.start_commands(&names)[0][..4], &["systemctl", "--user", "enable", "--now"]);
        let ld = Launchd {
            launchctl: "/bin/launchctl".into(),
            domain: "gui/501".into(),
            prefix: "dev.nucleus".into(),
            agents_dir: t.path().to_path_buf(),
            tmux: "tmux".into(),
        };
        let c: Vec<String> = ld.stop_commands(&names).iter().map(|c| c.join(" ")).collect();
        assert!(c.contains(&"/bin/launchctl disable gui/501/dev.nucleus.discord".to_string()), "{c:?}");
        assert!(c.contains(&"/bin/launchctl bootout gui/501/dev.nucleus.discord".to_string()));
    }

    #[test]
    fn installed_control_jobs_are_found_by_their_unit_or_plist_file() {
        let m = manifest();
        let jobs: Vec<String> = control_jobs(&m).into_iter().map(|(n, _, _)| n).collect();
        let t = tempfile::tempdir().unwrap();
        // A systemctl that reports nothing active.
        let fake = t.path().join("systemctl");
        std::fs::write(&fake, "#!/bin/sh\nexit 3\n").unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let sd = Systemd {
            systemctl: fake,
            units: control_jobs(&m).into_iter().map(|(n, u, s)| (n, u, s != Schedule::KeepAlive)).collect(),
            units_dir: t.path().join("units"),
            tmux: "tmux".into(),
        };
        std::fs::create_dir_all(t.path().join("units")).unwrap();
        assert!(sd.installed(&jobs).unwrap().is_empty());
        std::fs::write(t.path().join("units/nucleus-discord.service"), "").unwrap();
        assert_eq!(sd.installed(&jobs).unwrap(), vec!["discord".to_string()]);

        // A launchctl that knows only a loaded `dev.nucleus.discord` and
        // records each call (`/bin/false` does not exist on macOS).
        let fake_lc = t.path().join("launchctl");
        let calls = t.path().join("launchctl.calls");
        std::fs::write(
            &fake_lc,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\n[ \"$1 $2\" = \"print gui/501/dev.nucleus.discord\" ] && exit 0\nexit 113\n",
                calls.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_lc, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let ld = Launchd {
            launchctl: fake_lc,
            domain: "gui/501".into(),
            prefix: "dev.nucleus".into(),
            agents_dir: t.path().join("agents"),
            tmux: "tmux".into(),
        };
        std::fs::create_dir_all(t.path().join("agents")).unwrap();
        assert_eq!(ld.installed(&jobs).unwrap(), vec!["discord".to_string()], "loaded without a plist");
        let printed = std::fs::read_to_string(&calls).unwrap();
        assert!(printed.lines().any(|l| l == "print gui/501/dev.nucleus.reminders-tick"), "{printed}");
        std::fs::write(t.path().join("agents/dev.nucleus.reminders-tick.plist"), "").unwrap();
        assert_eq!(ld.installed(&jobs).unwrap(), vec!["discord".to_string(), "reminders-tick".to_string()]);
    }

    #[test]
    fn the_machine_role_comes_from_the_environment_or_dot_env() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join(".env"), "A=1\nNUCLEUS_MACHINE_ROLE=\"node\"\n").unwrap();
        if std::env::var("NUCLEUS_MACHINE_ROLE").is_err() {
            assert_eq!(machine_role(t.path()).as_deref(), Some("node"));
        }
    }
}
