//! Effects outside the generations directory, behind traits so the install,
//! window and rollback logic run in tests against a temporary root with no
//! code signing, no launchd and no messages.
//!
//! Production implementations: [`Codesign`] (ADR-030's check, by the
//! designated requirement), [`LaunchdServices`] (stop, start, restart and
//! health of the launchd jobs), [`ChannelAlerter`] (WhatsApp DM through the
//! outbound queue, ntfy) and [`DetachedLauncher`] (the window supervisor as
//! its own session).

use crate::store::{self, Layout};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub trait Verifier: Send + Sync {
    /// Ok when `path` carries the signature its Full Disk Access grant
    /// is tied to.
    fn verify(&self, path: &Path) -> Result<()>;
}

/// One launchd job that runs the binary, as `launchctl print` shows it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ServiceState {
    pub label: String,
    /// KeepAlive: a process should always run.
    pub resident: bool,
    pub loaded: bool,
    pub pid: Option<i64>,
    /// How many times launchd started it.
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

    /// Identifies the current boot of the machine; launchd's run counters
    /// start again at every boot (review M1).
    fn boot_id(&self) -> Result<String> {
        boot_time()
    }
}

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

pub trait Alerter: Send + Sync {
    /// Deliver `text`. `key` is unique per event, so a supervisor restarted
    /// in the middle of a window does not send the same alert twice.
    fn alert(&self, key: &str, text: &str);
}

pub trait Launcher: Send + Sync {
    /// Start the window supervisor from `bin` (the rollback target's copy).
    fn start_supervisor(&self, bin: &Path, layout: &Layout) -> Result<()>;
}

pub struct Deps<'a> {
    pub verifier: &'a dyn Verifier,
    pub services: &'a dyn Services,
    pub alerter: &'a dyn Alerter,
    pub launcher: &'a dyn Launcher,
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
    let started = Instant::now();
    let (ok, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (status.success(), false);
        }
        if started.elapsed() >= timeout {
            kill_group(pgid);
            let _ = child.wait();
            break (false, true);
        }
        std::thread::sleep(Duration::from_millis(20));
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

/// `[generations] verify_signature = false`.
pub struct NoVerify;
impl Verifier for NoVerify {
    fn verify(&self, _: &Path) -> Result<()> {
        Ok(())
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
}

/// Jobs never stopped by a restore: the proxy (it runs no Nucleus code) and
/// the window supervisor's own job.
const NOT_WRITERS: &[&str] = &["caddy", "generations-supervisor"];

impl LaunchdServices {
    pub fn from_env(root: &Path, stop_timeout: Duration) -> Result<Self> {
        let home = std::env::var("HOME").context("HOME is not set")?;
        Ok(Self {
            agents_dir: Path::new(&home).join("Library/LaunchAgents"),
            templates_dir: root.join("tools/launchd"),
            prefix: std::env::var("NUCLEUS_LAUNCHD_PREFIX").unwrap_or_else(|_| "dev.nucleus".to_string()),
            stop_timeout,
        })
    }

    fn domain() -> String {
        format!("gui/{}", unsafe { libc::getuid() })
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

    fn print(label: &str) -> Option<String> {
        let out = Command::new("launchctl").args(["print", &format!("{}/{label}", Self::domain())]).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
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
    fn restart(&self, installed_bin: &Path) -> Result<Vec<String>> {
        let mut restarted = Vec::new();
        let mut errors = Vec::new();
        for (_, v) in self.jobs()? {
            if let Some(label) = resident_label(&v, installed_bin) {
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

    fn stop_writers(&self, labels: &[String]) -> Result<()> {
        for label in labels {
            if Self::print(label).is_none() {
                continue;
            }
            let out = Command::new("launchctl").args(["bootout", &format!("{}/{label}", Self::domain())]).output()?;
            if !out.status.success() && Self::print(label).is_some() {
                bail!("launchctl bootout {label} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
        }
        let deadline = Instant::now() + self.stop_timeout;
        loop {
            let loaded: Vec<&String> = labels.iter().filter(|l| Self::print(l).is_some()).collect();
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
        let mut started = Vec::new();
        let mut errors = Vec::new();
        for label in labels {
            let plist = self.agents_dir.join(format!("{label}.plist"));
            // The operator removed the job meanwhile: nothing to start.
            if !plist.exists() {
                eprintln!("{label}: its plist was removed; not started again");
                continue;
            }
            if Self::print(label).is_some() {
                started.push(label.clone());
                continue;
            }
            let out = Command::new("launchctl").args(["bootstrap", &Self::domain()]).arg(&plist).output()?;
            if out.status.success() || Self::print(label).is_some() {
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

impl Alerter for ChannelAlerter {
    fn alert(&self, key: &str, text: &str) {
        let line = serde_json::json!({ "at": store::now(), "key": key, "text": text });
        let _ = store::append_line(&self.log, &line.to_string());
        for ch in &self.channels {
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
/// `tools/launchd/generations-supervisor.plist.example` starts the
/// supervisor every minute as well, through the location file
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn only_resident_jobs_of_the_installed_binary_restart() {
        let bin = Path::new("/w/target/release/nucleus");
        let daemon = serde_json::json!({"Label": "p.discord", "ProgramArguments": ["/w/target/release/nucleus", "discord"], "KeepAlive": true});
        let tick = serde_json::json!({"Label": "p.reminders-tick", "ProgramArguments": ["/w/target/release/nucleus", "reminders", "due"], "StartInterval": 60});
        let other = serde_json::json!({"Label": "p.whatsapp", "ProgramArguments": ["/usr/bin/npm", "start"], "KeepAlive": {"SuccessfulExit": false}});
        assert_eq!(resident_label(&daemon, bin).as_deref(), Some("p.discord"));
        assert_eq!(resident_label(&tick, bin), None);
        assert_eq!(resident_label(&other, bin), None);
    }

    #[test]
    fn a_hung_command_is_killed_at_the_deadline() {
        let t = tempfile::tempdir().unwrap();
        let s = script(t.path(), "hang.sh", "echo started\nsleep 30");
        let started = Instant::now();
        let out = run_with_timeout(&s, &[], t.path(), Duration::from_millis(500)).unwrap();
        assert!(out.timed_out && !out.ok);
        assert!(started.elapsed() < Duration::from_secs(5));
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

    #[test]
    fn launchctl_print_fields_are_read() {
        let text = "gui/501/p.discord = {\n\tstate = running\n\truns = 7\n\tpid = 4242\n\tlast exit code = 1\n}";
        let s = parse_print("p.discord", true, text);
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
}
