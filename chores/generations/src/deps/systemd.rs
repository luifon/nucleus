//! The Linux service manager (ADR-047 §4: launchd plists become systemd
//! units): the Nucleus systemd *user* units, read and controlled with
//! `systemctl --user`.
//!
//! A unit is a Nucleus job when `<units dir>/<name>.service` exists and
//! `tools/systemd/<name>.service.example` is its template, as a launchd job
//! is one when its plist has a template in `tools/launchd/`. A job with a
//! `<name>.timer` beside it is started by that timer: a restore stops the
//! timer with the service and starts the timer again, never the service.
//!
//! What a unit runs, whether it is resident and its counters come from
//! `systemctl --user show`, so drop-in files are taken into account.
//!
//! This module has no Linux-only calls; it builds on every Unix so its
//! tests run on the Mac too, with a fake `systemctl`. Only Linux selects it
//! ([`super::job_services`]).

use super::{NOT_WRITERS, ServiceState, Services};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The prefix of every unit template's name (`tools/systemd/nucleus-<job>.service.example`).
/// The installed unit is `<the instance's unit prefix>-<job>`
/// (`nucleus_core::instance_names`: `nucleus` for the live instance, the
/// test instance's prefix with `.` as `-` otherwise; fix round H2).
const TEMPLATE_PREFIX: &str = "nucleus-";

/// The properties [`SystemdServices`] reads from `systemctl show`.
const PROPERTIES: &str =
    "LoadState,ActiveState,MainPID,NRestarts,ExecMainCode,ExecMainStatus,ExecMainStartTimestampMonotonic,Restart,Type,ExecStart,UnitFileState";

pub struct SystemdServices {
    /// `$XDG_CONFIG_HOME/systemd/user` (default `~/.config/systemd/user`).
    pub units_dir: PathBuf,
    /// `<root>/tools/systemd`.
    pub templates_dir: PathBuf,
    /// The `systemctl` program (a fake one in tests).
    pub systemctl: PathBuf,
    /// How long a stop waits for the jobs to stop.
    pub stop_timeout: Duration,
    /// The instance's unit prefix, without the `-` (`nucleus`,
    /// `test-nucleus`).
    pub unit_prefix: String,
}

/// One Nucleus unit, by name without the `.service` suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Job {
    name: String,
    /// `<name>.timer` exists in the units directory.
    timer: bool,
}

/// The fields of `systemctl show` that the health check and the stop read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UnitShow {
    pub load_state: String,
    pub active_state: String,
    pub main_pid: Option<i64>,
    pub n_restarts: u64,
    /// `ExecMainCode`: 0 while the main process runs or before it ever ran,
    /// 1 (`CLD_EXITED`) after a normal exit, 2 or 3 after a signal.
    pub exec_main_code: i64,
    pub exec_main_status: i64,
    pub start_monotonic: u64,
    pub restart: String,
    pub service_type: String,
    /// The program of the first `ExecStart=` command.
    pub program: Option<PathBuf>,
    /// `UnitFileState`: `enabled`, `disabled`, …
    pub unit_file_state: String,
}

impl UnitShow {
    /// A process should always run: not `Type=oneshot`, and a `Restart=`
    /// policy other than `no` (launchd's KeepAlive).
    pub fn resident(&self) -> bool {
        self.service_type != "oneshot" && !self.restart.is_empty() && self.restart != "no"
    }

    /// Enabled to start with the user manager. A unit installed but not
    /// enabled is held back on purpose (ADR-047 review H4: a control job on
    /// a machine the control plane has not moved to yet).
    pub fn enabled(&self) -> bool {
        matches!(self.unit_file_state.as_str(), "enabled" | "enabled-runtime" | "linked" | "linked-runtime")
    }

    /// Active, or on its way in or out of it.
    pub fn running(&self) -> bool {
        matches!(self.active_state.as_str(), "active" | "activating" | "deactivating" | "reloading" | "refreshing")
    }

    /// The exit status of the last run, when the main process exited: the
    /// status after a normal exit, -1 after a signal.
    pub fn last_exit(&self) -> Option<i64> {
        match self.exec_main_code {
            1 => Some(self.exec_main_status),
            2 | 3 => Some(-1),
            _ => None,
        }
    }
}

/// Parse `systemctl show -p …` output (`Key=value` lines).
pub fn parse_show(text: &str) -> UnitShow {
    let map: HashMap<&str, &str> = text.lines().filter_map(|l| l.split_once('=')).collect();
    let get = |k: &str| map.get(k).map(|v| v.trim()).unwrap_or_default();
    UnitShow {
        load_state: get("LoadState").to_string(),
        active_state: get("ActiveState").to_string(),
        main_pid: get("MainPID").parse::<i64>().ok().filter(|p| *p > 0),
        n_restarts: get("NRestarts").parse().unwrap_or(0),
        exec_main_code: get("ExecMainCode").parse().unwrap_or(0),
        exec_main_status: get("ExecMainStatus").parse().unwrap_or(0),
        start_monotonic: get("ExecMainStartTimestampMonotonic").parse().unwrap_or(0),
        restart: get("Restart").to_string(),
        service_type: get("Type").to_string(),
        program: exec_start_program(get("ExecStart")),
        unit_file_state: get("UnitFileState").to_string(),
    }
}

/// The program of `systemctl show`'s `ExecStart=` value
/// (`{ path=/usr/bin/x ; argv[]=/usr/bin/x a ; … }`).
pub fn exec_start_program(value: &str) -> Option<PathBuf> {
    let start = value.find("path=")? + "path=".len();
    let rest = &value[start..];
    let end = rest.find(" ;").unwrap_or(rest.len());
    let path = rest[..end].trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// The state the window reads, from the service's and its timer's fields.
/// A job started by a timer is loaded while the timer is active; a resident
/// job's counter is its automatic restarts, any other job's counter is the
/// time of its last start.
pub fn service_state(name: &str, svc: &UnitShow, timer: Option<&UnitShow>) -> ServiceState {
    let resident = svc.resident();
    let loaded = svc.load_state == "loaded" && timer.is_none_or(UnitShow::running);
    ServiceState {
        label: name.to_string(),
        resident,
        loaded,
        pid: svc.main_pid,
        runs: if resident { svc.n_restarts } else { svc.start_monotonic },
        last_exit: svc.last_exit(),
    }
}

impl SystemdServices {
    pub fn from_env(root: &Path, stop_timeout: Duration) -> Result<Self> {
        let config = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            Some(c) => PathBuf::from(c),
            None => Path::new(&std::env::var_os("HOME").context("HOME is not set")?).join(".config"),
        };
        Ok(Self {
            units_dir: config.join("systemd/user"),
            templates_dir: root.join("tools/systemd"),
            systemctl: PathBuf::from("systemctl"),
            stop_timeout,
            unit_prefix: super::instance_names(root, nucleus_core::instance_names::Os::Linux)?.unit_prefix,
        })
    }

    /// The job of a unit name of this instance (`<unit prefix>-<job>`), when
    /// its template exists.
    fn job_of<'a>(&self, name: &'a str) -> Option<&'a str> {
        let job = name.strip_prefix(&format!("{}-", self.unit_prefix))?;
        (!job.is_empty() && self.templates_dir.join(format!("{TEMPLATE_PREFIX}{job}.service.example")).exists()).then_some(job)
    }

    /// Refuse a name that is not a unit of this instance (fix round H2).
    pub fn check_own(&self, names: &[String]) -> Result<()> {
        for n in names {
            if self.job_of(n).is_none() {
                bail!("{n} is not a unit of this instance (unit prefix {}-): nothing was stopped or started", self.unit_prefix);
            }
        }
        Ok(())
    }

    /// Every installed Nucleus unit that has a template.
    fn jobs(&self) -> Result<Vec<Job>> {
        let mut out = Vec::new();
        let entries = match std::fs::read_dir(&self.units_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e).with_context(|| format!("listing {}", self.units_dir.display())),
        };
        for e in entries {
            let file = e?.file_name().to_string_lossy().into_owned();
            let Some(name) = file.strip_suffix(".service") else { continue };
            if self.job_of(name).is_none() {
                continue;
            }
            out.push(Job { name: name.to_string(), timer: self.units_dir.join(format!("{name}.timer")).exists() });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    fn job(&self, name: &str) -> Job {
        Job { name: name.to_string(), timer: self.units_dir.join(format!("{name}.timer")).exists() }
    }

    fn systemctl(&self) -> Command {
        let mut c = Command::new(&self.systemctl);
        c.arg("--user");
        c
    }

    fn show(&self, unit: &str) -> Result<UnitShow> {
        let out = self
            .systemctl()
            .args(["show", unit, "-p", PROPERTIES])
            .output()
            .with_context(|| format!("running {} --user show {unit}", self.systemctl.display()))?;
        if !out.status.success() {
            bail!("systemctl --user show {unit} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(parse_show(&String::from_utf8_lossy(&out.stdout)))
    }

    /// The service and, when the job has one, its timer.
    fn states(&self, job: &Job) -> Result<(UnitShow, Option<UnitShow>)> {
        let svc = self.show(&format!("{}.service", job.name))?;
        let timer = if job.timer { Some(self.show(&format!("{}.timer", job.name))?) } else { None };
        Ok((svc, timer))
    }

    /// The job runs, or its timer can start it.
    fn is_running(&self, job: &Job) -> Result<bool> {
        let (svc, timer) = self.states(job)?;
        Ok(svc.running() || timer.as_ref().is_some_and(UnitShow::running))
    }

    /// The units a stop or a start acts on: the timer (when there is one)
    /// before the service.
    fn units(job: &Job) -> Vec<String> {
        let mut u = Vec::new();
        if job.timer {
            u.push(format!("{}.timer", job.name));
        }
        u.push(format!("{}.service", job.name));
        u
    }

    fn service_of<'a>(&self, name: &'a str) -> &'a str {
        self.job_of(name).unwrap_or(name)
    }
}

impl Services for SystemdServices {
    fn restart(&self, installed_bin: &Path) -> Result<Vec<String>> {
        let mut restarted = Vec::new();
        let mut errors = Vec::new();
        for job in self.jobs()? {
            let svc = self.show(&format!("{}.service", job.name))?;
            // A unit installed but not enabled stays down (review H4): a
            // restart would start it.
            if svc.program.as_deref() != Some(installed_bin) || !svc.resident() || !svc.enabled() {
                continue;
            }
            let ok = self.systemctl().args(["restart", &format!("{}.service", job.name)]).status().map(|s| s.success()).unwrap_or(false);
            if ok { restarted.push(job.name) } else { errors.push(format!("{}: systemctl --user restart failed", job.name)) }
        }
        if !errors.is_empty() {
            bail!("restarted {:?}; failed: {}", restarted, errors.join("; "));
        }
        Ok(restarted)
    }

    fn writers(&self, _installed_bin: &Path) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for job in self.jobs()? {
            if NOT_WRITERS.contains(&self.service_of(&job.name)) {
                continue;
            }
            if self.is_running(&job)? {
                out.push(job.name);
            }
        }
        Ok(out)
    }

    fn stop_writers(&self, labels: &[String]) -> Result<()> {
        self.check_own(labels)?;
        for name in labels {
            let job = self.job(name);
            if !self.is_running(&job)? {
                continue;
            }
            let out = self.systemctl().arg("stop").args(Self::units(&job)).output()?;
            if !out.status.success() && self.is_running(&job)? {
                bail!("systemctl --user stop {name} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
        }
        let deadline = Instant::now() + self.stop_timeout;
        loop {
            let mut running = Vec::new();
            for name in labels {
                if self.is_running(&self.job(name))? {
                    running.push(name.clone());
                }
            }
            if running.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("the jobs {:?} were still running after {}s", running, self.stop_timeout.as_secs());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn start_writers(&self, labels: &[String]) -> Result<Vec<String>> {
        self.check_own(labels)?;
        let mut started = Vec::new();
        let mut errors = Vec::new();
        for name in labels {
            // The operator removed the unit meanwhile: nothing to start.
            if !self.units_dir.join(format!("{name}.service")).exists() {
                eprintln!("{name}: its unit file was removed; not started again");
                continue;
            }
            let job = self.job(name);
            if self.is_running(&job)? {
                started.push(name.clone());
                continue;
            }
            // A timer job: the timer starts the service at its next time.
            let unit = Self::units(&job).remove(0);
            let out = self.systemctl().args(["start", &unit]).output()?;
            if out.status.success() || self.is_running(&job)? {
                started.push(name.clone());
            } else {
                errors.push(format!("{name}: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
        }
        if !errors.is_empty() {
            bail!("started {:?}; failed: {}", started, errors.join("; "));
        }
        Ok(started)
    }

    fn supervisor_job_text(&self) -> Option<String> {
        std::fs::read_to_string(self.units_dir.join(format!("{}-generations-supervisor.service", self.unit_prefix))).ok()
    }

    fn health(&self, installed_bin: &Path) -> Result<Vec<ServiceState>> {
        let mut out = Vec::new();
        for job in self.jobs()? {
            let (svc, timer) = self.states(&job)?;
            if svc.program.as_deref() != Some(installed_bin) {
                continue;
            }
            out.push(service_state(&job.name, &svc, timer.as_ref()));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const RUNNING: &str = "LoadState=loaded\nActiveState=active\nMainPID=4242\nNRestarts=1\nExecMainCode=0\nExecMainStatus=0\n\
ExecMainStartTimestampMonotonic=90000000\nRestart=on-failure\nType=simple\nUnitFileState=enabled\n\
ExecStart={ path=/w/target/release/nucleus ; argv[]=/w/target/release/nucleus dashboard ; ignore_errors=no ; start_time=[n/a] ; stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }\n";

    #[test]
    fn show_output_is_read() {
        let s = parse_show(RUNNING);
        assert_eq!(s.program.as_deref(), Some(Path::new("/w/target/release/nucleus")));
        assert!(s.resident() && s.running());
        assert_eq!((s.main_pid, s.n_restarts, s.last_exit()), (Some(4242), 1, None));

        let failed = "LoadState=loaded\nActiveState=failed\nMainPID=0\nNRestarts=0\nExecMainCode=1\nExecMainStatus=3\n\
ExecMainStartTimestampMonotonic=120000000\nRestart=no\nType=oneshot\nExecStart={ path=/w/target/release/nucleus ; argv[]=/w/target/release/nucleus reminders due }\n";
        let s = parse_show(failed);
        assert!(!s.resident() && !s.running());
        assert_eq!((s.main_pid, s.last_exit()), (None, Some(3)));
        let killed = parse_show("ExecMainCode=2\nExecMainStatus=9\n");
        assert_eq!(killed.last_exit(), Some(-1), "a signal is a failed exit");
        assert_eq!(parse_show("ExecStart=\n").program, None);
    }

    #[test]
    fn the_window_state_of_a_unit() {
        // A resident unit counts its automatic restarts; a timer job is
        // loaded while its timer is active and counts its starts by time.
        let svc = parse_show(RUNNING);
        let s = service_state("nucleus-dashboard", &svc, None);
        assert_eq!(s, ServiceState { label: "nucleus-dashboard".into(), resident: true, loaded: true, pid: Some(4242), runs: 1, last_exit: None });

        let tick = parse_show("LoadState=loaded\nActiveState=inactive\nMainPID=0\nExecMainCode=1\nExecMainStatus=0\nExecMainStartTimestampMonotonic=5000\nType=oneshot\nRestart=no\n");
        let timer_on = parse_show("LoadState=loaded\nActiveState=active\n");
        let timer_off = parse_show("LoadState=loaded\nActiveState=inactive\n");
        let s = service_state("nucleus-reminders-tick", &tick, Some(&timer_on));
        assert!(s.loaded && !s.resident);
        assert_eq!((s.runs, s.last_exit), (5000, Some(0)));
        assert!(!service_state("nucleus-reminders-tick", &tick, Some(&timer_off)).loaded, "a stopped timer starts nothing");
        let gone = parse_show("LoadState=not-found\nActiveState=inactive\n");
        assert!(!service_state("nucleus-x", &gone, None).loaded);
    }

    /// A fake `systemctl` that answers `show` from `<state>/<unit>` and logs
    /// every other call; `stop` and `start` change the state files.
    fn fake(dir: &Path) -> PathBuf {
        let p = dir.join("systemctl");
        let script = r#"#!/bin/sh
state="$(dirname "$0")/state"
shift # --user
cmd="$1"; shift
echo "$cmd $*" >> "$state/log"
case "$cmd" in
  show) cat "$state/$1" 2>/dev/null || printf 'LoadState=not-found\nActiveState=inactive\n' ;;
  stop) for u in "$@"; do [ -f "$state/$u" ] && sed -i.bak 's/^ActiveState=.*/ActiveState=inactive/' "$state/$u"; done ;;
  start|restart) for u in "$@"; do [ -f "$state/$u" ] && sed -i.bak 's/^ActiveState=.*/ActiveState=active/' "$state/$u"; done ;;
esac
exit 0
"#;
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(dir.join("state")).unwrap();
        crate::settle_written(&p);
        p
    }

    fn setup() -> (tempfile::TempDir, SystemdServices) {
        let t = tempfile::tempdir().unwrap();
        let units = t.path().join("units");
        let templates = t.path().join("templates");
        std::fs::create_dir_all(&units).unwrap();
        std::fs::create_dir_all(&templates).unwrap();
        for name in ["nucleus-dashboard", "nucleus-reminders-tick", "nucleus-generations-supervisor"] {
            std::fs::write(units.join(format!("{name}.service")), "").unwrap();
            std::fs::write(templates.join(format!("{name}.service.example")), "").unwrap();
        }
        for name in ["nucleus-reminders-tick", "nucleus-generations-supervisor"] {
            std::fs::write(units.join(format!("{name}.timer")), "").unwrap();
        }
        // Installed without a Nucleus template: not a Nucleus job.
        std::fs::write(units.join("nucleus-other.service"), "").unwrap();
        std::fs::write(units.join("syncthing.service"), "").unwrap();
        let systemctl = fake(t.path());
        let state = t.path().join("state");
        std::fs::write(state.join("nucleus-dashboard.service"), RUNNING).unwrap();
        std::fs::write(
            state.join("nucleus-reminders-tick.service"),
            "LoadState=loaded\nActiveState=inactive\nMainPID=0\nExecMainCode=1\nExecMainStatus=0\nExecMainStartTimestampMonotonic=7\nType=oneshot\nRestart=no\nExecStart={ path=/w/target/release/nucleus ; argv[]=/w/target/release/nucleus reminders due }\n",
        )
        .unwrap();
        std::fs::write(state.join("nucleus-reminders-tick.timer"), "LoadState=loaded\nActiveState=active\n").unwrap();
        std::fs::write(
            state.join("nucleus-generations-supervisor.service"),
            "LoadState=loaded\nActiveState=inactive\nType=oneshot\nExecStart={ path=/bin/sh ; argv[]=/bin/sh -c x }\n",
        )
        .unwrap();
        std::fs::write(state.join("nucleus-generations-supervisor.timer"), "LoadState=loaded\nActiveState=active\n").unwrap();
        let s = SystemdServices { units_dir: units, templates_dir: templates, systemctl, stop_timeout: Duration::from_secs(5), unit_prefix: "nucleus".into() };
        (t, s)
    }

    fn log(t: &tempfile::TempDir) -> String {
        std::fs::read_to_string(t.path().join("state/log")).unwrap_or_default()
    }

    #[test]
    fn health_and_restart_cover_the_units_of_the_installed_binary() {
        let (t, s) = setup();
        let bin = Path::new("/w/target/release/nucleus");
        let h = s.health(bin).unwrap();
        let labels: Vec<&str> = h.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["nucleus-dashboard", "nucleus-reminders-tick"], "units without a template and the /bin/sh supervisor are not listed");
        assert!(h[1].loaded, "the tick's timer is active");

        // Only the resident unit of the binary is restarted.
        assert_eq!(s.restart(bin).unwrap(), ["nucleus-dashboard"]);
        assert!(log(&t).contains("restart nucleus-dashboard.service"));
        assert!(!log(&t).contains("restart nucleus-reminders-tick"));

        // ADR-047 review H4: a resident unit installed but not enabled (a
        // control job before the import) is never started by a restart.
        let state = t.path().join("state/nucleus-dashboard.service");
        let text = std::fs::read_to_string(&state).unwrap().replace("UnitFileState=enabled", "UnitFileState=disabled").replace("ActiveState=active", "ActiveState=inactive");
        std::fs::write(&state, text).unwrap();
        std::fs::write(t.path().join("state/log"), "").unwrap();
        assert!(s.restart(bin).unwrap().is_empty());
        assert!(!log(&t).contains("restart nucleus-dashboard"));
    }

    #[test]
    fn a_restore_stops_and_starts_the_writers_with_their_timers() {
        let (t, s) = setup();
        let bin = Path::new("/w/target/release/nucleus");
        let writers = s.writers(bin).unwrap();
        assert_eq!(writers, ["nucleus-dashboard", "nucleus-reminders-tick"], "the supervisor's own job is never a writer");

        s.stop_writers(&writers).unwrap();
        let l = log(&t);
        assert!(l.contains("stop nucleus-dashboard.service"), "{l}");
        assert!(l.contains("stop nucleus-reminders-tick.timer nucleus-reminders-tick.service"), "the timer stops with its service: {l}");
        assert!(s.writers(bin).unwrap().is_empty());

        assert_eq!(s.start_writers(&writers).unwrap(), writers);
        let l = log(&t);
        assert!(l.contains("start nucleus-dashboard.service"), "{l}");
        assert!(l.contains("start nucleus-reminders-tick.timer"), "{l}");
        assert!(!l.contains("start nucleus-reminders-tick.service"), "a timer job is started by its timer: {l}");

        // A unit removed meanwhile is skipped.
        std::fs::remove_file(s.units_dir.join("nucleus-dashboard.service")).unwrap();
        s.stop_writers(&writers).unwrap();
        assert_eq!(s.start_writers(&writers).unwrap(), ["nucleus-reminders-tick"]);
    }

    /// Fix round H2: the units of a test instance (`test-nucleus-*`) on a
    /// machine that also has the live instance's units (`nucleus-*`): the
    /// test instance lists, stops and starts only its own; a list with a
    /// unit of the other instance is refused before anything is stopped.
    #[test]
    fn a_test_instance_acts_only_on_its_own_units() {
        let (t, mut s) = setup();
        let state = t.path().join("state");
        for name in ["test-nucleus-dashboard", "test-nucleus-reminders-tick"] {
            std::fs::write(s.units_dir.join(format!("{name}.service")), "").unwrap();
        }
        std::fs::write(s.units_dir.join("test-nucleus-reminders-tick.timer"), "").unwrap();
        std::fs::write(state.join("test-nucleus-dashboard.service"), RUNNING.replace("/w/", "/test/")).unwrap();
        std::fs::write(
            state.join("test-nucleus-reminders-tick.service"),
            "LoadState=loaded\nActiveState=inactive\nType=oneshot\nRestart=no\nExecStart={ path=/test/target/release/nucleus ; argv[]=/test/target/release/nucleus reminders due }\n",
        )
        .unwrap();
        std::fs::write(state.join("test-nucleus-reminders-tick.timer"), "LoadState=loaded\nActiveState=active\n").unwrap();
        s.unit_prefix = "test-nucleus".into();
        let writers = s.writers(Path::new("/test/target/release/nucleus")).unwrap();
        assert_eq!(writers, ["test-nucleus-dashboard", "test-nucleus-reminders-tick"], "only the test instance's units");
        let e = s.stop_writers(&["test-nucleus-dashboard".into(), "nucleus-dashboard".into()]).unwrap_err();
        assert!(format!("{e:#}").contains("nucleus-dashboard is not a unit of this instance"), "{e:#}");
        assert!(!log(&t).contains("stop "), "nothing was stopped: {}", log(&t));
        assert!(s.start_writers(&["nucleus-reminders-tick".into()]).is_err());
        assert!(!log(&t).contains("start "), "nothing was started");
        s.stop_writers(&writers).unwrap();
        assert!(log(&t).contains("stop test-nucleus-dashboard.service") && !log(&t).contains("stop nucleus-dashboard"), "{}", log(&t));
    }
}
