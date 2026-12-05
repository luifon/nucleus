//! Effects outside the generations directory, behind traits so the install,
//! window and rollback logic run in tests against a temporary root with no
//! code signing, no service manager and no messages.
//!
//! Production implementations, chosen per operating system by
//! [`signature_verifier`], [`job_services`] and [`boot_id`]:
//!
//! - macOS: [`macos::Codesign`] (ADR-030's check, by the designated
//!   requirement), [`macos::LaunchdServices`] (stop, start, restart and
//!   health of the launchd jobs) and the boot time from `kern.boottime`.
//! - Linux (ADR-047 nodes): no code signing, so [`GenerationHash`] checks
//!   that a file is a stored generation's binary by its SHA-256;
//!   [`systemd::SystemdServices`] manages the systemd user units; the boot is
//!   identified by `/proc/sys/kernel/random/boot_id`.
//! - Both: [`ChannelAlerter`] (WhatsApp DM through the outbound queue, ntfy),
//!   [`DetachedLauncher`] (the window supervisor as its own session) and
//!   [`ProcessTable`] (the processes of the installed binary an install
//!   waits for, ADR-049 C1).

#[cfg(target_os = "macos")]
pub mod macos;
pub mod systemd;

use crate::store::{self, Layout};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub trait Verifier: Send + Sync {
    /// Ok when `path` may be moved into place: on macOS it carries the
    /// signature its Full Disk Access grant is tied to; on Linux it is a
    /// stored generation's binary, by hash.
    fn verify(&self, path: &Path) -> Result<()>;
}

/// One job that runs the binary, as `launchctl print` (macOS) or
/// `systemctl --user show` (Linux) shows it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ServiceState {
    pub label: String,
    /// A process should always run: launchd's KeepAlive, or a systemd
    /// service that is not `Type=oneshot` and has a `Restart=` policy.
    pub resident: bool,
    pub loaded: bool,
    pub pid: Option<i64>,
    /// A counter that grows with every start since the boot. launchd: how
    /// many times it started the job. systemd, resident unit: `NRestarts`,
    /// the automatic restarts (a manual restart sets it to 0). systemd, other
    /// unit: `ExecMainStartTimestampMonotonic`, the microseconds since boot
    /// of its last start, which grows with every start. The window compares
    /// it with its baseline only within one boot ([`Services::boot_id`]).
    pub runs: u64,
    /// The exit status of its last run, when it has exited at least once.
    pub last_exit: Option<i64>,
}

pub trait Services: Send + Sync {
    /// Restart every service that keeps a process of `installed_bin`
    /// running, so it runs the file now at that path. Returns the names.
    fn restart(&self, installed_bin: &Path) -> Result<Vec<String>>;

    /// The loaded Nucleus jobs a restore stops: the jobs that run
    /// `installed_bin` and the jobs that start it as a command (the WhatsApp
    /// bot). The rollback writes this list to its journal before it stops
    /// any of them (review H2).
    fn writers(&self, installed_bin: &Path) -> Result<Vec<String>>;

    /// Loaded jobs to include in a whole-workspace cutover checkpoint.
    fn checkpoint_jobs(&self, installed_bin: &Path) -> Result<Vec<String>> {
        self.writers(installed_bin)
    }

    /// Stop the jobs in `labels` that are loaded and wait until none of
    /// them is. A job already unloaded counts as stopped. On failure nothing
    /// is started again here: the journal holds the list, and the caller
    /// starts them ([`Services::start_writers`]).
    fn stop_writers(&self, labels: &[String]) -> Result<()>;

    /// Load the jobs in `labels`; a job that is already loaded counts as
    /// started, and a job whose definition was removed is skipped. Fails
    /// unless every other one is loaded.
    fn start_writers(&self, labels: &[String]) -> Result<Vec<String>>;

    /// The state of every job that runs `installed_bin`.
    fn health(&self, installed_bin: &Path) -> Result<Vec<ServiceState>>;
    /// F-L: the installed generations-supervisor job's file (unit or plist),
    /// if any: the install reads whether it starts the supervisor in the
    /// background (`supervisor-detached`).
    fn supervisor_job_text(&self) -> Option<String> {
        None
    }

    /// Identifies the current boot of the machine; the run counters start
    /// again at every boot (review M1).
    fn boot_id(&self) -> Result<String> {
        boot_id()
    }
}

/// Identifies the current boot: `kern.boottime` on macOS.
#[cfg(target_os = "macos")]
pub fn boot_id() -> Result<String> {
    macos::boot_time()
}

/// The kernel's random identifier of the current boot.
pub const LINUX_BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

/// Identifies the current boot: the kernel's boot identifier on Linux. The
/// boot time that `/proc/stat` shows (`btime`) is computed from the clock at
/// every read and moves when the clock is corrected; a change there would
/// look like a reboot and count every earlier run against the window.
#[cfg(target_os = "linux")]
pub fn boot_id() -> Result<String> {
    read_boot_id(Path::new(LINUX_BOOT_ID))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn boot_id() -> Result<String> {
    bail!("this operating system has no boot identifier the window supervisor can read")
}

/// The boot identifier in `path` (one line, a UUID on Linux).
pub fn read_boot_id(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let id = text.trim();
    if id.is_empty() {
        bail!("{} is empty", path.display());
    }
    Ok(id.to_string())
}

/// The check that runs before a file is moved over the installed binary
/// (`[generations] verify_signature = true`): the code signature on macOS,
/// the generation hash on Linux.
#[cfg(target_os = "macos")]
pub fn signature_verifier(l: &Layout) -> Box<dyn Verifier> {
    Box::new(macos::Codesign::from_env(l))
}

#[cfg(not(target_os = "macos"))]
pub fn signature_verifier(l: &Layout) -> Box<dyn Verifier> {
    Box::new(GenerationHash { layout: l.clone() })
}

/// The service manager of the jobs that run the binary
/// (`[generations] restart_services = true`): launchd on macOS, systemd user
/// units on Linux.
#[cfg(target_os = "macos")]
pub fn job_services(root: &Path, stop_timeout: Duration) -> Result<Box<dyn Services>> {
    Ok(Box::new(macos::LaunchdServices::from_env(root, stop_timeout)?))
}

#[cfg(target_os = "linux")]
pub fn job_services(root: &Path, stop_timeout: Duration) -> Result<Box<dyn Services>> {
    Ok(Box::new(systemd::SystemdServices::from_env(root, stop_timeout)?))
}

/// The machine-wide names of the instance whose workspace is `root` (fix
/// rounds H2, M1): its prefix from the settings of that instance
/// (`nucleus_core::instance::instance_prefix`: the environment, else
/// `<root>/.env`; an empty value counts as unset), the names derived by
/// `nucleus_core::instance_names`, the one place every install script
/// asks. A prefix that is not the default and does not match the pattern
/// is refused.
pub fn instance_names(root: &Path, os: nucleus_core::instance_names::Os) -> Result<nucleus_core::instance_names::Names> {
    let prefix = nucleus_core::instance::instance_prefix(root);
    if let Some(p) = prefix.as_deref().filter(|p| *p != nucleus_core::instance_names::DEFAULT_PREFIX) {
        if let Some(why) = nucleus_core::instance_names::pattern_problem(p) {
            bail!("{why}; no job of this instance can be named");
        }
    }
    Ok(nucleus_core::instance_names::names_for(prefix.as_deref(), os))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn job_services(_root: &Path, _stop_timeout: Duration) -> Result<Box<dyn Services>> {
    bail!("[generations] restart_services = true needs launchd (macOS) or systemd (Linux); set it to false here")
}

/// The job that starts the window supervisor every minute, for messages.
#[cfg(target_os = "macos")]
pub const SUPERVISOR_JOB: &str = "the generations-supervisor launchd job";
#[cfg(not(target_os = "macos"))]
pub const SUPERVISOR_JOB: &str = "the nucleus-generations-supervisor systemd timer";

/// Jobs never stopped by a restore: the proxy (it runs no Nucleus code) and
/// the window supervisor's own job.
pub const NOT_WRITERS: &[&str] = &["caddy", "generations-supervisor"];

/// Jobs from tools/jobs.toml that can write checkpointed state or start
/// one of those writers. The supervisor also writes generations state.
pub(crate) const MAC_CHECKPOINT_JOBS: &[&str] = &[
    "backup",
    "bot-restart",
    "discord",
    "distiller",
    "generations-supervisor",
    "gmail-metabolism",
    "machine-upkeep",
    "models-check",
    "news-fetcher",
    "node",
    "nucleus-dashboard",
    "reminders-tick",
    "services-check",
    "skill-gap-learner",
    "skill-learner-machine",
    "swarm-clone",
    "swarm-report",
    "vault-check",
    "vault-sync",
    "whatsapp",
    "work-tick",
];

pub trait Alerter: Send + Sync {
    /// Deliver `text`. `key` is unique per event, so a supervisor restarted
    /// in the middle of a window does not send the same alert twice.
    fn alert(&self, key: &str, text: &str);

    fn check_failed(&self, key: &str, text: &str, _window: &crate::window::Window, _round: &crate::window::Round) {
        self.alert(key, text);
    }

    fn checks_passed(&self) {}
}

pub trait Launcher: Send + Sync {
    /// Start the window supervisor from `bin` (the rollback target's copy).
    fn start_supervisor(&self, bin: &Path, layout: &Layout) -> Result<()>;

    /// Start the install's guard (fix round H1): a detached process of the
    /// installing binary that undoes the install when the installer ends
    /// while the journal `txn` is still preparing ([`crate::guard`]).
    fn start_guard(&self, layout: &Layout, txn: &str, installer: &nucleus_core::restore_gate::GateProc) -> Result<()>;
}

/// One running process, as the operating system's process table shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    pub pid: i64,
    /// Its command line (`ps -o command=` on macOS, `/proc/<pid>/cmdline`
    /// on Linux), for messages and to recognise a task worker.
    pub command: String,
    /// The kernel's start time of the process
    /// (`nucleus_core::sandbox::command::process_start`), so a reused pid
    /// is another process (fix round H3).
    pub start: Option<u64>,
}

impl Proc {
    /// The identity the install gate records.
    pub fn gate_proc(&self) -> nucleus_core::restore_gate::GateProc {
        nucleus_core::restore_gate::GateProc { pid: self.pid as i32, start: self.start }
    }
}

impl std::fmt::Display for Proc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pid {} ({})", self.pid, self.command)
    }
}

pub trait Processes: Send + Sync {
    /// Every running process whose executable file is `bin`, read from the
    /// process table: the executable's path as the kernel records it, not
    /// the command line, so a relative or `PATH` invocation counts. A
    /// process of a file that was already replaced at that path counts as
    /// well where the kernel still reports the path (Linux marks it
    /// ` (deleted)`).
    fn of_binary(&self, bin: &Path) -> Result<Vec<Proc>>;

    /// Processes of this user whose executable cannot be read (Linux: the
    /// `/proc/<pid>/exe` link of a process of the same user that cannot be
    /// resolved), for the wait's messages (fix round L6). Default: none.
    fn unreadable(&self) -> Vec<i64> {
        Vec::new()
    }
}

/// The operating system's process table: `proc_listallpids` and
/// `proc_pidpath` on macOS, `/proc/<pid>/exe` on Linux.
pub struct ProcessTable;

impl Processes for ProcessTable {
    fn of_binary(&self, bin: &Path) -> Result<Vec<Proc>> {
        let want = nucleus_core::config::physical_path(bin);
        let mut out = Vec::new();
        for (pid, exe) in executables()? {
            let exe = exe.to_string_lossy();
            let exe = exe.strip_suffix(" (deleted)").unwrap_or(&exe);
            if nucleus_core::config::physical_path(Path::new(exe)) == want || Path::new(exe) == want {
                out.push(Proc { pid, command: command_line(pid), start: nucleus_core::sandbox::command::process_start(pid as i32) });
            }
        }
        Ok(out)
    }

    #[cfg(target_os = "linux")]
    fn unreadable(&self) -> Vec<i64> {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: getuid never fails.
        let uid = unsafe { libc::getuid() };
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir("/proc") else { return out };
        for e in entries.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i64>().ok()) else { continue };
            let same_user = std::fs::metadata(e.path()).is_ok_and(|m| m.uid() == uid);
            if same_user && std::fs::read_link(e.path().join("exe")).is_err() && e.path().join("exe").symlink_metadata().is_ok() {
                out.push(pid);
            }
        }
        out
    }
}

/// Every process the caller may inspect, with the path of its executable.
#[cfg(target_os = "macos")]
fn executables() -> Result<Vec<(i64, PathBuf)>> {
    // SAFETY: a null buffer asks for the number of processes.
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if n <= 0 {
        bail!("proc_listallpids failed: {}", std::io::Error::last_os_error());
    }
    let mut pids: Vec<libc::c_int> = vec![0; n as usize + 64];
    let bytes = (pids.len() * std::mem::size_of::<libc::c_int>()) as libc::c_int;
    // SAFETY: the buffer holds `bytes` bytes.
    let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    if got <= 0 {
        bail!("proc_listallpids failed: {}", std::io::Error::last_os_error());
    }
    pids.truncate(got as usize);
    let mut out = Vec::new();
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    for pid in pids.into_iter().filter(|p| *p > 0) {
        // SAFETY: the buffer holds PROC_PIDPATHINFO_MAXSIZE bytes.
        let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if len > 0 {
            use std::os::unix::ffi::OsStrExt;
            out.push((pid as i64, PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..len as usize]))));
        }
    }
    Ok(out)
}

#[cfg(target_os = "linux")]
fn executables() -> Result<Vec<(i64, PathBuf)>> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").context("listing /proc")? {
        let Ok(e) = e else { continue };
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i64>().ok()) else { continue };
        // A process that ended meanwhile, or one of another user, is skipped.
        if let Ok(exe) = std::fs::read_link(e.path().join("exe")) {
            out.push((pid, exe));
        }
    }
    Ok(out)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn executables() -> Result<Vec<(i64, PathBuf)>> {
    bail!("this operating system has no process table the install can read")
}

#[cfg(target_os = "linux")]
fn command_line(pid: i64) -> String {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| String::from_utf8_lossy(&b).split('\0').filter(|a| !a.is_empty()).collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
fn command_line(pid: i64) -> String {
    Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub struct Deps<'a> {
    pub verifier: &'a dyn Verifier,
    pub services: &'a dyn Services,
    pub alerter: &'a dyn Alerter,
    pub launcher: &'a dyn Launcher,
    pub processes: &'a dyn Processes,
}

// ── commands with a deadline ───────────────────────────────────────────────

/// Bytes kept of each output stream of a check; the rest is read and
/// dropped, so a check that writes without end uses neither memory nor
/// disk beyond this (review M1).
pub const OUTPUT_CAP: usize = 1 << 20;

#[derive(Debug, Clone)]
pub struct CmdOutput {
    pub ok: bool,
    /// The first [`OUTPUT_CAP`] bytes of stdout.
    pub stdout: String,
    /// True when stdout was longer than [`OUTPUT_CAP`].
    pub stdout_truncated: bool,
    /// The end of stdout and stderr, for messages.
    pub tail: String,
    pub timed_out: bool,
}

/// What a reader thread kept of one stream.
struct Kept {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: u64,
}

fn read_bounded(mut r: impl Read) -> Kept {
    let mut head = Vec::new();
    let mut tail: Vec<u8> = Vec::new();
    let mut total = 0u64;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        total += n as u64;
        if head.len() < OUTPUT_CAP {
            let take = n.min(OUTPUT_CAP - head.len());
            head.extend_from_slice(&buf[..take]);
        }
        tail.extend_from_slice(&buf[..n]);
        if tail.len() > 2 * 4096 {
            tail.drain(..tail.len() - 4096);
        }
    }
    Kept { head, tail, total }
}

fn kill_group(pgid: u32) {
    // SAFETY: a signal to the child's own process group; ESRCH (no such
    // group) is ignored.
    unsafe {
        libc::kill(-(pgid as i32), libc::SIGKILL);
    }
}

/// Run `program args` in `cwd` with a deadline, in its own process group.
/// Its output goes through pipes into bounded buffers ([`OUTPUT_CAP`]). On
/// timeout, and also after a normal exit, the whole process group is killed,
/// so no descendant of the check is left running.
pub fn run_with_timeout(program: &Path, args: &[String], cwd: &Path, timeout: Duration) -> Result<CmdOutput> {
    run_with_timeout_clock(program, args, cwd, timeout, &mut WallCommandClock(Instant::now()))
}

trait CommandClock {
    fn begin(&mut self);
    fn elapsed(&self) -> Duration;
    fn poll(&mut self);
}
struct WallCommandClock(Instant);
impl CommandClock for WallCommandClock {
    fn begin(&mut self) { self.0 = Instant::now(); }
    fn elapsed(&self) -> Duration { self.0.elapsed() }
    fn poll(&mut self) { std::thread::sleep(Duration::from_millis(20)); }
}

fn run_with_timeout_clock(program: &Path, args: &[String], cwd: &Path, timeout: Duration, clock: &mut impl CommandClock) -> Result<CmdOutput> {
    use std::os::unix::process::CommandExt;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .with_context(|| format!("starting {}", program.display()))?;
    let pgid = child.id();
    let (tx_out, rx_out) = std::sync::mpsc::channel();
    let (tx_err, rx_err) = std::sync::mpsc::channel();
    let out = child.stdout.take().expect("piped stdout");
    let err = child.stderr.take().expect("piped stderr");
    std::thread::spawn(move || {
        let _ = tx_out.send(read_bounded(out));
    });
    std::thread::spawn(move || {
        let _ = tx_err.send(read_bounded(err));
    });
    clock.begin();
    let (ok, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (status.success(), false);
        }
        if clock.elapsed() >= timeout {
            kill_group(pgid);
            let _ = child.wait();
            break (false, true);
        }
        clock.poll();
    };
    // Descendants that outlive the check are killed with it.
    kill_group(pgid);
    let wait = Duration::from_secs(2);
    let empty = || Kept { head: Vec::new(), tail: b"(output not read: a process outside the check's group keeps it open)".to_vec(), total: 0 };
    let o = rx_out.recv_timeout(wait).unwrap_or_else(|_| empty());
    let e = rx_err.recv_timeout(wait).unwrap_or_else(|_| empty());
    let stdout = String::from_utf8_lossy(&o.head).into_owned();
    let stdout_truncated = o.total > o.head.len() as u64;
    let out_tail = String::from_utf8_lossy(&o.tail).into_owned();
    let err_tail = String::from_utf8_lossy(&e.tail).into_owned();
    let mut tail =
        format!("{}{}", out_tail.trim_end(), if err_tail.trim().is_empty() { String::new() } else { format!("\n{}", err_tail.trim_end()) });
    if timed_out {
        tail = format!("no answer within {}s. {tail}", timeout.as_secs());
    }
    Ok(CmdOutput { ok, stdout, stdout_truncated, tail: last_chars(tail.trim(), 400), timed_out })
}

pub fn last_chars(s: &str, n: usize) -> String {
    let count = s.chars().count();
    if count <= n { s.to_string() } else { s.chars().skip(count - n).collect() }
}

/// The Linux check (no code signing, ADR-047 §4): the file's SHA-256 is the
/// recorded hash of a generation in the generations directory. The callers
/// verify the copy that is about to be renamed over the installed binary and
/// a rollback target, both made from a stored generation, so a file changed
/// after it was stored, or a file that never was a generation, is refused.
pub struct GenerationHash {
    pub layout: Layout,
}

impl Verifier for GenerationHash {
    fn verify(&self, path: &Path) -> Result<()> {
        let sha = store::sha256_file(path).with_context(|| format!("hashing {}", path.display()))?;
        for n in self.layout.generations()? {
            if store::load_record(&self.layout, n).is_ok_and(|r| r.sha256 == sha) {
                return Ok(());
            }
        }
        bail!("{} matches the recorded hash of no stored generation (sha256 {sha})", path.display())
    }
}

/// `[generations] verify_signature = false`.
pub struct NoVerify;
impl Verifier for NoVerify {
    fn verify(&self, _: &Path) -> Result<()> {
        Ok(())
    }
}

// ── services ───────────────────────────────────────────────────────────────

/// `[generations] restart_services = false`: no service is managed. A
/// restore then stops no job; the gate and the writers lock still keep
/// every process from writing (`nucleus_core::restore_gate`).
pub struct NoRestart;
impl Services for NoRestart {
    fn restart(&self, _: &Path) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn writers(&self, _: &Path) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn stop_writers(&self, _: &[String]) -> Result<()> {
        Ok(())
    }
    fn start_writers(&self, _: &[String]) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn health(&self, _: &Path) -> Result<Vec<ServiceState>> {
        Ok(Vec::new())
    }
}

// ── alerts ─────────────────────────────────────────────────────────────────

/// Appends every alert to `<dir>/alerts.log`, then delivers it on the
/// configured channels. The WhatsApp DM goes through the outbound queue that
/// the TypeScript bot drains, so it does not depend on the Rust build under
/// check.
pub struct ChannelAlerter {
    pub root: PathBuf,
    pub log: PathBuf,
    pub channels: Vec<String>,
}

impl ChannelAlerter {
    /// The channels an alert uses on this machine: on a retired machine (an
    /// ADR-047 node) the WhatsApp queue is refused, so `whatsapp-dm` goes
    /// through ntfy (review r4 M3).
    pub fn channels_here(&self) -> Vec<String> {
        self.channels.iter().fold(Vec::new(), |mut out, ch| { if !out.contains(ch) { out.push(ch.clone()); } out })
    }
}

impl ChannelAlerter {
    fn deliver(&self, key: &str, text: &str, record: impl FnOnce() -> Result<bool>) {
        let line = serde_json::json!({ "at": store::now(), "key": key, "text": text });
        let _ = store::append_line(&self.log, &line.to_string());
        match record() {
            Ok(true) => return,
            Ok(false) => {},
            Err(e) => { eprintln!("update alert could not be recorded: {e:#}"); return; }
        }
        for ch in &self.channels_here() {
            let res = deliver(&self.root, ch, key, text);
            // `deliver` closed its database; the supervisor, which runs for
            // the whole window, must not keep a restore waiting.
            nucleus_core::restore_gate::release_shared(&self.root);
            if let Err(e) = res {
                let line = serde_json::json!({ "at": store::now(), "key": key, "channel": ch, "error": format!("{e:#}") });
                let _ = store::append_line(&self.log, &line.to_string());
                eprintln!("alert {key} on {ch} failed: {e:#}");
            }
        }
    }
}

impl Alerter for ChannelAlerter {
    fn alert(&self, key: &str, text: &str) {
        self.deliver(key, text, || nucleus_core::swarm::notices::record_local(
            &self.root, nucleus_core::swarm::wire::AlertKind::Generations, generation_needs_action(key),
        ));
    }

    fn check_failed(&self, key: &str, text: &str, window: &crate::window::Window, round: &crate::window::Round) {
        self.deliver(key, text, || nucleus_core::swarm::notices::record_generation_check_failure(
            &self.root, window.candidate, window.started_at, round.checks.iter().filter(|c| !c.ok).map(|c| c.name.as_str()),
        ));
    }

    fn checks_passed(&self) {
        if let Err(e) = nucleus_core::swarm::notices::record_local(&self.root, nucleus_core::swarm::wire::AlertKind::Generations, false) {
            eprintln!("the update alert could not be cleared: {e:#}");
        }
    }
}

/// Success/recovery events have local history only in a swarm. The keys
/// are code-owned by the installer, guard and supervisor, never error text.
fn generation_needs_action(key:&str)->bool {
    !(key.contains(":recovered:") || [":accepted",":rolled-back",":recovered-rollback",":install-abandoned",":rollback-undone",":services-started",":guard"].iter().any(|s|key.ends_with(s)))
}
#[cfg(test)]
#[test]
fn s13_update_recoveries_are_history_and_failed_work_needs_the_operator() {
    for suffix in ["accepted","rolled-back","recovered-rollback","install-abandoned","rollback-undone","services-started","guard","recovered:123"] {assert!(!generation_needs_action(&format!("window:{suffix}")),"{suffix}");}
    for suffix in ["recovery-failed","settings","abandoned","reserve","rollback-blocked","rollback-interrupted","failed:123"] {assert!(generation_needs_action(&format!("window:{suffix}")),"{suffix}");}
}

fn deliver(root: &Path, channel: &str, key: &str, text: &str) -> Result<()> {
    let root = root.to_path_buf();
    let (channel, key, text) = (channel.to_string(), key.to_string(), text.to_string());
    run_async(async move {
        match channel.as_str() {
            "whatsapp-dm" => {
                let pool = nucleus_core::whatsapp_queue::open(&root).await?;
                nucleus_core::whatsapp_queue::enqueue_text_once(
                    &pool,
                    nucleus_core::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
                    &text,
                    "generations",
                    &format!("generations:{key}"),
                )
                .await?;
                Ok(())
            }
            "ntfy" => {
                let cfg = nucleus_core::ntfy::NtfyConfig::from_env()
                    .ok_or_else(|| anyhow!("ntfy needs NUCLEUS_NTFY_URL, NUCLEUS_NTFY_TOPIC and NUCLEUS_NTFY_TOKEN"))?;
                let n = nucleus_core::ntfy::Notification {
                    title: Some("Nucleus update"),
                    message: &text,
                    priority: Some(nucleus_core::ntfy::Priority::High),
                    tags: &["warning"],
                    click: None,
                };
                nucleus_core::ntfy::publish(&cfg, &root, &n).await?;
                Ok(())
            }
            other => bail!("unknown alert channel {other:?}"),
        }
    })
}

/// Run a future to completion on a new thread with its own runtime, so
/// synchronous code can call it from inside or outside a Tokio runtime.
pub fn run_async<T, F>(f: F) -> Result<T>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T>> + Send + 'static,
{
    std::thread::spawn(move || tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(f))
        .join()
        .map_err(|_| anyhow!("the async task panicked"))?
}

// ── supervisor launch ──────────────────────────────────────────────────────

/// Starts `<bin> generations supervise --root <root> --dir <dir>` in its
/// own session (setsid), with its output in `<dir>/supervisor.log`, so it
/// outlives the shell that ran the install. The launchd job
/// `tools/launchd/generations-supervisor.plist.example` (macOS) or the
/// systemd timer `tools/systemd/nucleus-generations-supervisor.timer.example`
/// (Linux) starts the supervisor every minute as well, through the location file
/// (`memory/generations-location`), which resumes a window or a transaction
/// after a reboot; a second supervisor exits at once (`supervisor.lock`).
pub struct DetachedLauncher;

impl Launcher for DetachedLauncher {
    fn start_supervisor(&self, bin: &Path, layout: &Layout) -> Result<()> {
        use std::os::unix::process::CommandExt;
        let log = std::fs::OpenOptions::new().create(true).append(true).open(layout.supervisor_log())?;
        let mut cmd = Command::new(bin);
        cmd.args(["generations", "supervise", "--root"])
            .arg(&layout.root)
            .arg("--dir")
            .arg(&layout.dir)
            .current_dir(&layout.root)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        // SAFETY: setsid is async-signal-safe and touches no Rust state.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn().with_context(|| format!("starting the window supervisor {}", bin.display()))?;
        Ok(())
    }

    /// `<this binary> generations guard --root <root> --dir <dir> --txn <id>
    /// --pid <installer> --start <its start time>`, in its own session, its
    /// output in `<dir>/guard.log`, so a closed terminal or a signal to the
    /// installer's process group does not end it.
    fn start_guard(&self, layout: &Layout, txn: &str, installer: &nucleus_core::restore_gate::GateProc) -> Result<()> {
        use std::os::unix::process::CommandExt;
        let bin = std::env::current_exe().context("locating the installing binary")?;
        let log = std::fs::OpenOptions::new().create(true).append(true).open(layout.dir.join("guard.log"))?;
        let mut cmd = Command::new(&bin);
        cmd.args(["generations", "guard", "--root"])
            .arg(&layout.root)
            .arg("--dir")
            .arg(&layout.dir)
            .args(["--txn", txn, "--pid", &installer.pid.to_string(), "--start", &installer.start.map(|s| s.to_string()).unwrap_or_default()])
            .current_dir(&layout.root)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        // SAFETY: setsid is async-signal-safe and touches no Rust state.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn().with_context(|| format!("starting the install guard {}", bin.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::settle_written(&p);
        p
    }

    #[test]
    fn a_hung_command_is_killed_at_the_deadline() {
        // Time advances only after the child announced startup, rather
        // than assuming the OS schedules it within half a wall second.
        struct Clock { elapsed: Duration, ready: PathBuf, safety: Instant }
        impl CommandClock for Clock {
            fn begin(&mut self) { self.elapsed = Duration::ZERO; self.safety = Instant::now(); }
            fn elapsed(&self) -> Duration { self.elapsed }
            fn poll(&mut self) {
                if std::fs::read_to_string(&self.ready).ok().and_then(|s|s.parse::<i32>().ok()).is_some() || self.safety.elapsed() >= Duration::from_secs(60) {
                    self.elapsed += Duration::from_millis(100);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let t = tempfile::tempdir().unwrap();
        let ready = t.path().join("ready");
        let s = script(t.path(), "hang.sh", r#"echo started
printf '%s' "$$" > ready
sleep 300
echo finished > finished"#);
        let mut clock = Clock { elapsed: Duration::ZERO, ready: ready.clone(), safety: Instant::now() };
        let timeout = Duration::from_millis(500);
        let out = run_with_timeout_clock(&s, &[], t.path(), timeout, &mut clock).unwrap();
        assert!(out.timed_out && !out.ok);
        assert_eq!(clock.elapsed, timeout, "the deadline, not the child's normal exit, ended the command");
        let pid: i32 = std::fs::read_to_string(ready).expect("waiting for child startup (60-second safety limit)").parse().unwrap();
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "the hung parent was killed and reaped");
        assert!(!t.path().join("finished").exists(), "the long sleep never finished");
        assert!(out.tail.contains("started"));
    }

    #[test]
    fn a_noisy_check_is_bounded_and_its_descendants_are_killed() {
        // Review M1: a check that writes without end, and one that leaves a
        // writing descendant behind, use bounded memory and no disk, and
        // nothing of them keeps running.
        let t = tempfile::tempdir().unwrap();
        let noisy = script(t.path(), "noisy.sh", "yes 'a line of output from a broken self-test'");
        let out = run_with_timeout(&noisy, &[], t.path(), Duration::from_secs(2)).unwrap();
        assert!(out.timed_out);
        assert_eq!(out.stdout.len(), OUTPUT_CAP, "stdout is kept up to the cap");
        assert!(out.stdout_truncated);
        assert!(out.tail.chars().count() <= 400);

        let marker = t.path().join("child-ran");
        let leaver = script(
            t.path(),
            "leaver.sh",
            &format!("(sleep 2; touch '{}') &\necho parent done\nexit 0", marker.display()),
        );
        let out = run_with_timeout(&leaver, &[], t.path(), Duration::from_secs(10)).unwrap();
        assert!(out.ok && !out.timed_out, "{}", out.tail);
        std::thread::sleep(Duration::from_secs(3));
        assert!(!marker.exists(), "the descendant left behind by the check was killed with its group");
    }


    /// ADR-049 C1: the process table finds a process by the path of its
    /// executable, whatever its command line says, and only that one.
    #[test]
    fn the_process_table_finds_the_processes_of_one_executable() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("nucleus");
        std::fs::copy("/bin/sleep", &bin).unwrap();
        let other = t.path().join("other");
        std::fs::copy("/bin/sleep", &other).unwrap();
        crate::settle_written(&bin);
        crate::settle_written(&other);
        let mut child = Command::new(&bin).arg("30").spawn().unwrap();
        let mut not_it = Command::new(&other).arg("30").spawn().unwrap();
        let pid = child.id() as i64;
        let deadline = Instant::now() + Duration::from_secs(10);
        let found = loop {
            let found = ProcessTable.of_binary(&bin).unwrap();
            if !found.is_empty() || Instant::now() >= deadline {
                break found;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let _ = child.kill();
        let _ = not_it.kill();
        let _ = child.wait();
        let _ = not_it.wait();
        assert_eq!(found.iter().map(|p| p.pid).collect::<Vec<_>>(), vec![pid], "{found:?}");
        assert!(found[0].command.contains("30"), "{found:?}");
        assert!(ProcessTable.of_binary(&bin).unwrap().is_empty(), "an ended process is gone");
    }

    #[test]
    fn the_boot_identifier_is_read_from_its_file() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("boot_id");
        std::fs::write(&p, "1b4e28ba-2fa1-11d2-883f-0016d3cca427\n").unwrap();
        assert_eq!(read_boot_id(&p).unwrap(), "1b4e28ba-2fa1-11d2-883f-0016d3cca427");
        std::fs::write(&p, "\n").unwrap();
        assert!(read_boot_id(&p).is_err(), "an empty file identifies no boot");
        assert!(read_boot_id(&t.path().join("missing")).is_err());
    }

    #[test]
    fn this_machine_has_a_boot_identifier() {
        // macOS: kern.boottime; Linux: the kernel's boot_id. Two reads in one
        // boot agree.
        let a = boot_id().unwrap();
        assert!(!a.is_empty());
        assert_eq!(a, boot_id().unwrap());
    }

    #[test]
    fn the_generation_hash_accepts_only_a_stored_generation() {
        // The Linux check (no code signing): a file passes when its SHA-256
        // is the recorded hash of a stored generation.
        let t = tempfile::tempdir().unwrap();
        let l = Layout::new(&t.path().join("root"), &t.path().join("gens"));
        let bin = script(t.path(), "build", "echo build one");
        let sha = store::sha256_file(&bin).unwrap();
        std::fs::create_dir_all(l.gen_dir(1)).unwrap();
        std::fs::copy(&bin, l.gen_bin(1)).unwrap();
        let record = serde_json::json!({
            "format": store::FORMAT, "number": 1, "version": "nucleus 0.0.0", "created_at": "2026-11-11T00:00:00Z",
            "sha256": sha, "adopted": false
        });
        std::fs::write(l.gen_dir(1).join("generation.json"), record.to_string()).unwrap();
        store::load_record(&l, 1).expect("the test record is a valid generation record");

        let v = GenerationHash { layout: l.clone() };
        let copy = t.path().join("copy");
        std::fs::copy(&bin, &copy).unwrap();
        v.verify(&copy).expect("a copy of generation 1 passes");
        v.verify(&l.gen_bin(1)).expect("generation 1 itself passes");

        let other = script(t.path(), "other", "echo another build");
        let e = v.verify(&other).unwrap_err();
        assert!(format!("{e:#}").contains("no stored generation"), "{e:#}");
        std::fs::write(&copy, b"changed after it was stored").unwrap();
        assert!(v.verify(&copy).is_err(), "a changed copy is refused");
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn linux_verifies_by_generation_hash() {
        // No code signing outside macOS: the verifier is the generation hash.
        let t = tempfile::tempdir().unwrap();
        let l = Layout::new(t.path(), &t.path().join("gens"));
        let e = signature_verifier(&l).verify(&script(t.path(), "x", "true")).unwrap_err();
        assert!(format!("{e:#}").contains("no stored generation"), "{e:#}");
        assert!(SUPERVISOR_JOB.contains("systemd"));
    }
}
