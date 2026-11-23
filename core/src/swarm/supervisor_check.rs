//! F-S (after the third upgrade): can this node's window supervisor read
//! the settings?
//!
//! During and after an install, the generations-supervisor job runs
//! `<generations dir>/supervisor/nucleus`, the binary of the previous
//! generation (the rollback target, ADR-043 §3). A build before this one
//! refuses a whole `nucleus.toml` that holds a key it does not know. That
//! binary cannot be changed, so the newer build asks it: it runs the old
//! binary's own `generations status --root <root>` (present in every build
//! that has generations; read-only; it passes the same start gate and the
//! same `[generations]` read as `generations supervise`), bounded in time,
//! and reads the outcome into a closed list ([`SupervisorCause`]).
//!
//! The result is kept in `memory/swarm/supervisor-check.json` with the
//! fingerprint of the settings file and of the supervisor binary it was
//! taken for, so the reporter repeats the check only when one of them
//! changed, and with the time the cause was first seen (the episode of the
//! needs-you line and the one notice).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub use swarm_proto::wire::{SupervisorCause, SupervisorProblem};

/// Where the last check is kept.
pub const FILE: &str = "memory/swarm/supervisor-check.json";
/// How long the old binary may take to answer.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// The job's log (the systemd unit and the launchd plist append to it).
pub const JOB_LOG: &str = "memory/generations-supervisor.log";

/// What one check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// No generation is installed (no `memory/generations-location`).
    NoGeneration,
    /// The supervisor read the settings and answered.
    Ok,
    /// It cannot run, for this cause.
    Cause(SupervisorCause),
}

/// The generations directory this node's job uses.
pub fn generations_dir(ws: &Path) -> Option<PathBuf> {
    match std::fs::read_to_string(ws.join("memory/generations-location")) {
        Ok(t) if !t.trim().is_empty() => Some(PathBuf::from(t.trim())),
        _ => None,
    }
}

/// The supervisor binary the job starts.
pub fn supervisor_bin(ws: &Path) -> Option<PathBuf> {
    generations_dir(ws).map(|d| d.join("supervisor/nucleus"))
}

fn executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Run the check now (blocking, at most [`TIMEOUT`] plus the time to end
/// the process).
pub fn run(ws: &Path) -> Outcome {
    run_with(ws, TIMEOUT)
}

pub fn run_with(ws: &Path, timeout: Duration) -> Outcome {
    let Some(sup) = supervisor_bin(ws) else { return Outcome::NoGeneration };
    run_bin(&sup, ws, timeout)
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

/// What a check was taken for: the settings file's bytes and the
/// supervisor binary's identity.
fn fingerprint(ws: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    let mut h = Sha256::new();
    match std::fs::read(ws.join("nucleus.toml")) {
        Ok(b) => h.update(&b),
        Err(_) => h.update(b"\0no-settings"),
    }
    match supervisor_bin(ws).and_then(|p| std::fs::metadata(&p).ok().map(|m| (p, m))) {
        Some((p, m)) => h.update(format!("{}:{}:{}:{}:{}:{}", p.display(), m.dev(), m.ino(), m.len(), m.mtime(), m.mode()).as_bytes()),
        None => h.update(b"\0no-supervisor"),
    }
    // A test instance's gate also reads the workspace's .env.
    if let Ok(b) = std::fs::read(ws.join(".env")) {
        h.update(&b);
    }
    format!("{:x}", h.finalize())
}

/// The kept result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    pub fingerprint: String,
    pub checked_wall: i64,
    /// None: the supervisor answered (or no generation is installed).
    pub problem: Option<SupervisorProblem>,
    /// L2: the last check did not answer (timed out, could not be started,
    /// another failure of the status command): it says nothing, so the
    /// kept problem stays and the check runs again at this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_wall: Option<i64>,
}

/// L2: how long after a check that did not answer it runs again.
pub const RETRY_AFTER_MS: i64 = 60_000;

pub fn load(ws: &Path) -> Option<Kept> {
    std::fs::read_to_string(ws.join(FILE)).ok().and_then(|t| serde_json::from_str(&t).ok())
}

fn save(ws: &Path, k: &Kept) {
    if let Ok(bytes) = serde_json::to_vec(k) {
        if let Some(dir) = ws.join(FILE).parent() {
            if !dir.is_dir() {
                return;
            }
        }
        let _ = super::role::write_private(&ws.join(FILE), &bytes);
    }
}

/// The problem the last check found, when the settings and the binary are
/// still those it was taken for.
pub fn current(ws: &Path) -> Option<SupervisorProblem> {
    load(ws).filter(|k| k.fingerprint == fingerprint(ws)).and_then(|k| k.problem)
}

/// Check when the settings file or the supervisor binary changed since the
/// last check (or there was none), and keep the result. Returns the
/// problem now known. `now_wall`: the episode's start when a new cause is
/// found; the same cause keeps its first time.
pub fn refresh(ws: &Path, now_wall: i64) -> Option<SupervisorProblem> {
    let fp = fingerprint(ws);
    let kept = load(ws);
    if let Some(k) = kept.as_ref().filter(|k| k.fingerprint == fp && k.retry_wall.is_none_or(|r| now_wall < r)) {
        return k.problem.clone();
    }
    refresh_now(ws, fp, kept, now_wall)
}

/// Check now, whatever was kept.
pub fn check_now(ws: &Path, now_wall: i64) -> Option<SupervisorProblem> {
    let fp = fingerprint(ws);
    let kept = load(ws);
    refresh_now(ws, fp, kept, now_wall)
}

fn refresh_now(ws: &Path, fp: String, kept: Option<Kept>, now_wall: i64) -> Option<SupervisorProblem> {
    let earlier = kept.as_ref().and_then(|k| k.problem.clone());
    let problem = match run(ws) {
        Outcome::NoGeneration | Outcome::Ok => None,
        // L2: a failure of another kind (a timeout, a start error while the
        // binary is replaced, another error of the status command) says
        // nothing about the settings: the kept result stays, and the check
        // runs again after a while instead of only after the next edit. The
        // job's own line names a real start failure ([`job_failure`]).
        Outcome::Cause(c) if !c.found_by_check() => {
            let keep = kept.filter(|k| k.fingerprint == fp).and_then(|k| k.problem);
            save(ws, &Kept { fingerprint: fp, checked_wall: now_wall, problem: keep.clone(), retry_wall: Some(now_wall + RETRY_AFTER_MS) });
            return keep;
        }
        Outcome::Cause(cause) => {
            // L3: the episode is the cause's kind; a second refused key
            // after the first was removed is the same problem.
            let same = earlier.filter(|p| p.cause.same_kind(&cause));
            Some(SupervisorProblem {
                since_wall: same.as_ref().map(|p| p.since_wall).unwrap_or(now_wall),
                install_refused_wall: same.and_then(|p| p.install_refused_wall),
                cause,
            })
        }
    };
    save(ws, &Kept { fingerprint: fp, checked_wall: now_wall, problem: problem.clone(), retry_wall: None });
    problem
}

/// M1: an install refused to start because the supervisor it would use
/// cannot run (`cause`). Kept with the node's problem (the same episode
/// when the kind is the same), so the problem becomes a notice.
pub fn record_install_refusal(ws: &Path, cause: &SupervisorCause, now_wall: i64) {
    let kept = load(ws);
    let earlier = kept.as_ref().and_then(|k| k.problem.clone()).filter(|p| p.cause.same_kind(cause));
    let problem = SupervisorProblem {
        cause: cause.clone(),
        since_wall: earlier.as_ref().map(|p| p.since_wall).unwrap_or(now_wall),
        install_refused_wall: Some(now_wall),
    };
    save(ws, &Kept { fingerprint: fingerprint(ws), checked_wall: now_wall, problem: Some(problem), retry_wall: None });
}

/// M1 (review after the acceptance), the operator's rule: does it need
/// him? Outside a check window a supervisor that cannot run supervises
/// nothing, and nothing needs supervising; the next install replaces it
/// with the installed generation, and refuses to start when that one
/// cannot run either. So the problem is a needs-you line (the list and the
/// instance check), and a pushed notice only once an install refused
/// because of it, or once it has stood `notice_after` (`[swarm]
/// supervisor_notice_after`, default 168h).
pub fn notice_due(p: &SupervisorProblem, now_wall: i64, notice_after_ms: Option<i64>) -> bool {
    p.install_refused_wall.is_some() || notice_after_ms.is_some_and(|after| now_wall.saturating_sub(p.since_wall) >= after)
}

/// The job's own failure line (finding 5) when it is the last line of its
/// log and was written within `within`: the status it names.
pub fn job_failure(ws: &Path, within: Duration) -> Option<Option<i32>> {
    use std::io::{Read, Seek, SeekFrom};
    let path = ws.join(JOB_LOG);
    let mut f = std::fs::File::open(&path).ok()?;
    let m = f.metadata().ok()?;
    let age = m.modified().ok().and_then(|t| t.elapsed().ok()).unwrap_or(Duration::MAX);
    if age > within {
        return None;
    }
    let len = m.len();
    f.seek(SeekFrom::Start(len.saturating_sub(4096))).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let last = lines.last()?;
    // The job's last run ended with "the jobs beat goes stale" (or, from a
    // job of finding 5's form, with its one status line).
    const MARK: &str = "ended at once with status ";
    if !(last.contains("jobs beat goes stale") || last.contains(MARK)) {
        return None;
    }
    let line = lines.iter().rev().take(4).find(|l| l.starts_with("generations-supervisor: the window supervisor") && l.contains(MARK))?;
    let at = line.find(MARK)?;
    let n = line[at + MARK.len()..].split(|c: char| !c.is_ascii_digit()).next()?.parse().ok();
    Some(n)
}

/// Why the jobs beat is stale, for a node whose self-check found "jobs not
/// running": the check's cause, else the job's own failure line, else
/// None (the scheduler did not run the job, or nothing says why).
pub fn stale_cause(ws: &Path, within: Duration, now_wall: i64) -> Option<SupervisorProblem> {
    if let Some(p) = current(ws) {
        return Some(p);
    }
    job_failure(ws, within).map(|status| SupervisorProblem { cause: SupervisorCause::StartFailed { status }, since_wall: now_wall, install_refused_wall: None })
}

/// H1 (review after the acceptance): the consequence, in one code-owned
/// sentence: what the cause changes, and until when.
pub fn consequence(cause: &SupervisorCause) -> &'static str {
    match cause {
        SupervisorCause::SettingsRefused { .. } | SupervisorCause::SupervisorMissing => {
            "Outside a check window it changes nothing; an upgrade's check window on this node is not supervised until the supervisor is replaced, which the next install does with the installed generation (it refuses to start when that one cannot run either)"
        }
        SupervisorCause::StartFailed { .. } => "No supervisor runs on this node, so a check window there is not supervised and its jobs beat goes stale",
    }
}

/// The choices, in one code-owned sentence, for the needs-you line, the
/// notice and the instance check. No advice to leave anything as it is.
pub fn ways_out(cause: &SupervisorCause) -> &'static str {
    match cause {
        SupervisorCause::SettingsRefused { .. } => {
            "Choices: run 'nucleus generations supervisor-from-current' on this node outside a check window, remove the key from nucleus.toml, or install the next build"
        }
        SupervisorCause::SupervisorMissing => {
            "Choices: run 'nucleus generations supervisor-from-current' on this node outside a check window, or install the next build"
        }
        SupervisorCause::StartFailed { .. } => "See memory/generations-supervisor.log on this node",
    }
}

/// The node's own line: "<node>'s window supervisor <cause>. <consequence>.
/// <choices>."
pub fn line(node: &str, cause: &SupervisorCause) -> String {
    format!("{node}'s window supervisor (the rollback target's binary) {}. {}. {}.", cause.text(), consequence(cause), ways_out(cause))
}

#[cfg(test)]
pub(crate) mod tests;
