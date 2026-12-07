//! Check that the previous generation can read the current settings.

use std::path::Path;
use std::time::{Duration, Instant};

/// How long the old binary may take to answer.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// What one check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The supervisor read the settings and answered.
    Ok,
    /// It cannot run, for this cause.
    Cause(SupervisorCause),
}

fn executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// M1: the same check of a given binary (the install asks the binary it is
/// about to make the supervisor, before it opens a window).
pub fn run_bin(sup: &Path, ws: &Path, timeout: Duration) -> Outcome {
    if !executable(sup) {
        return Outcome::Cause(SupervisorCause::SupervisorMissing);
    }
    use std::os::unix::process::CommandExt;
    let spawn = || {
        std::process::Command::new(sup)
            .process_group(0)
            .args(["generations", "status", "--root"])
            .arg(ws)
            .current_dir(ws)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
    };
    // A binary just replaced by rename can still be open for writing in a
    // process that forked meanwhile (ETXTBSY for a moment): try again
    // briefly before calling it a start failure.
    let mut child = spawn();
    for _ in 0..5 {
        match &child {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                std::thread::sleep(Duration::from_millis(50));
                child = spawn();
            }
            _ => break,
        }
    }
    let mut child = match child {
        Ok(c) => c,
        Err(_) => return Outcome::Cause(SupervisorCause::StartFailed { status: None }),
    };
    // Read standard error on its own thread, so a full pipe never blocks
    // the child (bounded to 64 KiB). L5: the result comes through a
    // channel, so a descendant that left the group and keeps the pipe open
    // cannot hold the check: after the child ended, the reader is waited
    // for a bounded time and then left behind.
    let mut stderr = child.stderr.take();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let read = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let into = read.clone();
    std::thread::spawn(move || {
        use std::io::Read;
        if let Some(e) = stderr.as_mut() {
            let mut chunk = [0u8; 4096];
            loop {
                match e.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut b = into.lock().unwrap_or_else(|p| p.into_inner());
                        let room = (64 * 1024usize).saturating_sub(b.len());
                        b.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
        }
        let _ = tx.send(());
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if started.elapsed() < timeout => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                // The whole group: a child of the binary keeps no pipe open.
                // SAFETY: kill(2) on the group this spawn created.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let Some(status) = status else {
        return Outcome::Cause(SupervisorCause::StartFailed { status: None });
    };
    let _ = rx.recv_timeout(READER_WAIT);
    let err = String::from_utf8_lossy(&read.lock().unwrap_or_else(|p| p.into_inner())).into_owned();
    if status.success() {
        return Outcome::Ok;
    }
    match refused_key(&err) {
        Some(key) => Outcome::Cause(SupervisorCause::SettingsRefused { key }),
        None => Outcome::Cause(SupervisorCause::StartFailed { status: status.code() }),
    }
}

/// L5: how long the standard-error reader is waited for after the child
/// ended.
pub const READER_WAIT: Duration = Duration::from_secs(2);

/// The key a settings loader refused as unknown, from its error text
/// (serde's "unknown field `x`", as toml and figment print it). The older
/// binary's words cannot be changed, so they are read, but only where they
/// are about the settings file (L1): the line that says "unknown field"
/// must name `nucleus.toml` (anyhow's "loading nucleus.toml: unknown field
/// `x`", figment's "... for key ... in <path>/nucleus.toml TOML file") and
/// no other file (a generation record or the window file of a newer build
/// is a `.json` file, a start failure of another kind). `""` (settings
/// refused, no key named) when the line is about the settings but the key
/// cannot be read.
pub fn refused_key(err: &str) -> Option<String> {
    let line = err.lines().find(|l| l.contains("unknown field") && l.contains("nucleus.toml") && !l.contains(".json"))?;
    let at = line.find("unknown field")?;
    let rest = &line[at..];
    let key = rest.split('`').nth(1).unwrap_or("").to_string();
    Some(if SupervisorCause::key_ok(&key) { key } else { String::new() })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorCause {
    /// The supervisor binary refuses `nucleus.toml` because of a key it
    /// does not know (a key of a newer build).
    SettingsRefused { key: String },
    /// `<generations dir>/supervisor/nucleus` is missing or not executable.
    SupervisorMissing,
    /// It did not start, or ended at once with this status, for another
    /// reason (from the job's own line, finding 5).
    StartFailed { status: Option<i32> },
}
impl SupervisorCause {
    /// Whether the key has the form of a TOML key path this code names.
    pub fn key_ok(key: &str) -> bool {
        !key.is_empty() && key.len() <= 64 && key.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
    }
    /// One code-owned phrase.
    pub fn text(&self) -> String {
        match self {
            Self::SettingsRefused { key } if Self::key_ok(key) => format!("refuses nucleus.toml because of the key `{key}` (and possibly others of this build), which its older build does not know"),
            Self::SettingsRefused { .. } => "refuses nucleus.toml because of a key its older build does not know".into(),
            Self::SupervisorMissing => "is missing (the generations folder has no supervisor/nucleus)".into(),
            Self::StartFailed { status: Some(n) } => format!("did not start or ended at once with status {n}"),
            Self::StartFailed { status: None } => "did not start".into(),
        }
    }
}
