//! Effects outside the generations directory, behind traits so the install,
//! window and rollback logic run in tests against a temporary root with no
//! code signing, no launchd and no messages.
//!
//! Production implementations: [`Codesign`] (ADR-030's check),
//! [`LaunchdServices`] (restart of the jobs that keep a process of the
//! binary), [`ChannelAlerter`] (WhatsApp DM through the outbound queue,
//! ntfy) and [`DetachedLauncher`] (the window supervisor as its own
//! session).

use crate::store::{self, Layout};
use anyhow::{Context, Result, anyhow, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub trait Verifier: Send + Sync {
    /// Ok when `path` carries the signature its Full Disk Access grant
    /// is tied to.
    fn verify(&self, path: &Path) -> Result<()>;
}

pub trait Services: Send + Sync {
    /// Restart every service that keeps a process of `installed_bin`
    /// running, so it runs the file now at that path. Returns the names.
    fn restart(&self, installed_bin: &Path) -> Result<Vec<String>>;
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

#[derive(Debug, Clone)]
pub struct CmdOutput {
    pub ok: bool,
    pub stdout: String,
    /// The end of stdout and stderr, for messages.
    pub tail: String,
    pub timed_out: bool,
}

/// Run `program args` in `cwd` with a deadline. On timeout the whole
/// process group is killed (a hung candidate may have children).
pub fn run_with_timeout(program: &Path, args: &[String], cwd: &Path, timeout: Duration) -> Result<CmdOutput> {
    use std::os::unix::process::CommandExt;
    let mut out = tempfile::tempfile()?;
    let mut err = tempfile::tempfile()?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(err.try_clone()?)
        .process_group(0)
        .spawn()
        .with_context(|| format!("starting {}", program.display()))?;
    let started = Instant::now();
    let (ok, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (status.success(), false);
        }
        if started.elapsed() >= timeout {
            // SAFETY: signal to the child's own process group.
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.wait();
            break (false, true);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let read = |f: &mut std::fs::File| -> String {
        use std::io::{Read, Seek};
        let mut s = String::new();
        let _ = f.seek(std::io::SeekFrom::Start(0));
        let _ = f.read_to_string(&mut s);
        s
    };
    let stdout = read(&mut out);
    let stderr = read(&mut err);
    let mut tail = format!("{}{}", stdout.trim_end(), if stderr.trim().is_empty() { String::new() } else { format!("\n{}", stderr.trim_end()) });
    if timed_out {
        tail = format!("no answer within {}s. {tail}", timeout.as_secs());
    }
    Ok(CmdOutput { ok, stdout, tail: last_chars(tail.trim(), 400), timed_out })
}

pub fn last_chars(s: &str, n: usize) -> String {
    let count = s.chars().count();
    if count <= n { s.to_string() } else { s.chars().skip(count - n).collect() }
}

// ── code signing ───────────────────────────────────────────────────────────

/// `codesign --verify --strict` plus the signing authority, as
/// `tools/build.sh verify` checks it.
pub struct Codesign {
    pub authority: String,
}

impl Codesign {
    pub fn from_env() -> Self {
        Self { authority: std::env::var("NUCLEUS_CODESIGN_CN").unwrap_or_else(|_| "Nucleus Code Signing".to_string()) }
    }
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
        Ok(())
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

/// The launchd jobs in `~/Library/LaunchAgents/<prefix>.*.plist`.
pub struct LaunchdServices {
    pub agents_dir: PathBuf,
    pub prefix: String,
}

impl LaunchdServices {
    pub fn from_env() -> Result<Self> {
        let home = std::env::var("HOME").context("HOME is not set")?;
        Ok(Self {
            agents_dir: Path::new(&home).join("Library/LaunchAgents"),
            prefix: std::env::var("NUCLEUS_LAUNCHD_PREFIX").unwrap_or_else(|_| "dev.nucleus".to_string()),
        })
    }
}

/// From a plist converted to JSON: the label, when the job runs
/// `installed_bin` with KeepAlive (a resident process of the old file). Jobs
/// started by an interval run the file at the path anew on every run and
/// are not restarted.
pub fn resident_label(plist: &serde_json::Value, installed_bin: &Path) -> Option<String> {
    let label = plist.get("Label")?.as_str()?;
    let program = plist
        .get("ProgramArguments")
        .and_then(|a| a.as_array())
        .and_then(|a| a.first())
        .and_then(|p| p.as_str())
        .or_else(|| plist.get("Program").and_then(|p| p.as_str()))?;
    if Path::new(program) != installed_bin {
        return None;
    }
    let keep_alive = match plist.get("KeepAlive") {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Object(_)) => true,
        _ => false,
    };
    keep_alive.then(|| label.to_string())
}

impl Services for LaunchdServices {
    fn restart(&self, installed_bin: &Path) -> Result<Vec<String>> {
        let uid = unsafe { libc::getuid() };
        let mut restarted = Vec::new();
        let mut errors = Vec::new();
        let entries = match std::fs::read_dir(&self.agents_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(restarted),
            Err(e) => return Err(e.into()),
        };
        for e in entries {
            let path = e?.path();
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if !name.starts_with(&format!("{}.", self.prefix)) || !name.ends_with(".plist") {
                continue;
            }
            let out = Command::new("plutil").args(["-convert", "json", "-o", "-"]).arg(&path).output()?;
            if !out.status.success() {
                errors.push(format!("{name}: plutil failed"));
                continue;
            }
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
                errors.push(format!("{name}: not a plist"));
                continue;
            };
            if let Some(label) = resident_label(&v, installed_bin) {
                let target = format!("gui/{uid}/{label}");
                let ok = Command::new("launchctl").args(["kickstart", "-k", &target]).status().map(|s| s.success()).unwrap_or(false);
                if ok { restarted.push(label) } else { errors.push(format!("{label}: kickstart -k failed")) }
            }
        }
        if !errors.is_empty() {
            bail!("restarted {:?}; failed: {}", restarted, errors.join("; "));
        }
        Ok(restarted)
    }
}

/// `[generations] restart_services = false`.
pub struct NoRestart;
impl Services for NoRestart {
    fn restart(&self, _: &Path) -> Result<Vec<String>> {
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

/// Starts `<bin> generations supervise --root <root>` in its own session
/// (setsid), with its output in `<dir>/supervisor.log`, so it outlives the
/// shell that ran the install. The launchd job
/// `tools/launchd/generations-supervisor.plist.example` starts the same
/// file every minute as well, which resumes a window after a reboot; a
/// second supervisor exits at once (`supervisor.lock`).
pub struct DetachedLauncher;

impl Launcher for DetachedLauncher {
    fn start_supervisor(&self, bin: &Path, layout: &Layout) -> Result<()> {
        use std::os::unix::process::CommandExt;
        let log = std::fs::OpenOptions::new().create(true).append(true).open(layout.supervisor_log())?;
        let mut cmd = Command::new(bin);
        cmd.args(["generations", "supervise", "--root"])
            .arg(&layout.root)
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
        let script = t.path().join("hang.sh");
        std::fs::write(&script, "#!/bin/sh\necho started\nsleep 30\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        let out = run_with_timeout(&script, &[], t.path(), Duration::from_millis(500)).unwrap();
        assert!(out.timed_out && !out.ok);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(out.tail.contains("started"));
    }
}
