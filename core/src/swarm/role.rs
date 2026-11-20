//! The stored answer and the node's role (ADR-049 §2.3: "Each node stores
//! the decider's last answer").
//!
//! `memory/swarm/answer.json` (per machine, never cloned, not writable by
//! the sessions' sandboxes) holds the decider's signed answer exactly as
//! received, the sleep-counting clock's reading and the boot identity at the
//! moment the report it answers was SENT, the wall times (display only) and
//! the highest term this node has stored. It is written whole (a temporary
//! file, flushed, renamed, the folder flushed).
//!
//! What survives a restart: a process restart within the same boot reads
//! the file and keeps the remaining validity (the sleep-counting clock goes
//! on). After a reboot the clock starts again at zero, so the stored send
//! time means nothing: the boot identity differs and the answer gives no
//! permit until a new answer arrives (fact F15: Linux
//! `/proc/sys/kernel/random/boot_id`, macOS `kern.bootsessionuuid`). The
//! highest term survives both.
//!
//! There is no yes-or-no "is this node the primary" (review S2-01): a
//! control tick takes a permit for its own maximum duration.
//!
//! The answer's signature is checked every time the file is read, not only
//! when it arrives, so an answer changed in the file gives no permit.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use swarm_proto::wire::{InstanceKind, Signed};

use crate::config::SwarmConfig;

/// The format this build writes.
pub const ANSWER_FORMAT: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAnswer {
    pub format: u32,
    /// The decider's answer, as received.
    pub answer: Signed,
    /// The sleep-counting clock when the report was sent, milliseconds.
    pub sent_at_boot_ms: u64,
    /// The boot identity at that moment.
    pub boot_id: String,
    pub sent_at_wall: i64,
    pub received_at_wall: i64,
    /// The highest term this node has stored.
    pub highest_term: u64,
    /// The sleep-counting clock (this boot) when the first answer of this
    /// term that named this node was sent (review S2-02: the self-check's
    /// "named for" survives a reporter restart).
    #[serde(default)]
    pub named_since_boot_ms: Option<u64>,
    /// The latest term in which a stored answer named this node as primary
    /// (package S4: a demoted primary keeps writing its own copy of the
    /// shared databases in that term, [`shared_writes`]). Absent in files
    /// written before S4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named_term: Option<u64>,
}

/// Read the stored answer: Ok(None) when there is none.
pub fn load(ws: &Path) -> std::result::Result<Option<StoredAnswer>, String> {
    let p = ws.join(super::ANSWER_FILE);
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let a: StoredAnswer = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if a.format != ANSWER_FORMAT {
        return Err(format!("format {}", a.format));
    }
    Ok(Some(a))
}

/// Write `a` whole: temporary file, flush, rename, folder flush.
pub fn store(ws: &Path, a: &StoredAnswer) -> Result<()> {
    write_private(&ws.join(super::ANSWER_FILE), &serde_json::to_vec(a)?)
}

/// Write `bytes` to `path` (mode 0600) through a flushed temporary file and
/// a rename, then flush the folder.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().context("a file in a folder")?;
    std::fs::create_dir_all(dir)?;
    // Review S2b-05: a temporary name per writer (process and counter), so
    // two writers of one file never write into the same temporary file.
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{}.{}.{n}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("file"), std::process::id()));
    {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Review S2b-05: run `f` holding the exclusive lock of `path` (the file
/// `<path>.lock`, `flock`), so that a load, compare and store of `path` by
/// two processes (the resident reporter and the node daemon's probe, two
/// promise requests) never interleave.
pub(crate) fn with_lock<T>(path: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let dir = path.parent().context("a file in a folder")?;
    std::fs::create_dir_all(dir)?;
    let lock_path = dir.join(format!(".{}.lock", path.file_name().and_then(|n| n.to_str()).unwrap_or("file")));
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path)?;
    lock.lock()?;
    let r = f();
    drop(lock);
    r
}

/// What the takeover half needs of this node's settings, read on its own
/// (like `config::load_vault_sync`), so that the gate and intake can ask
/// without loading every setting.
#[derive(Debug, Clone)]
pub struct Local {
    pub cfg: SwarmConfig,
    /// `[nodes] name`.
    pub node: String,
    pub instance: InstanceKind,
}

impl Local {
    pub fn load(ws: &Path) -> Result<Local> {
        let (cfg, node, test) = crate::config::load_swarm(ws)?;
        Ok(Local { cfg, node, instance: InstanceKind::of(test) })
    }
}

/// The node's role from the stored answer, now, for display
/// (`nucleus swarm status`): never a check (review S2-01). Every check takes
/// a permit (`gate::permit`), which has a deadline and reads the promise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// The stored answer names this node and is still valid.
    Primary { term: u64, remaining: Duration },
    /// The stored answer names another node or nobody, or has expired, or
    /// cannot be used; `primary` as the answer says, when it is usable.
    NotPrimary { primary: Option<String>, term: u64, why: super::gate::Refusal },
}

// ── the role gate of the control jobs (package S6) ─────────────────────────

/// Whether `nucleus <name> <args…>` is the command of a control job that
/// starts, runs and ends (`super::control_jobs::CONTROL_JOB_COMMANDS`,
/// generated from `tools/jobs.toml`): the job's words are a prefix of the
/// command line.
pub fn control_job_command(name: &str, args: &[String]) -> Option<&'static [&'static str]> {
    super::control_jobs::CONTROL_JOB_COMMANDS.iter().copied().find(|words| {
        words.first() == Some(&name) && words.len() <= args.len() + 1 && words[1..].iter().zip(args).all(|(w, a)| w == a)
    })
}

/// The role gate (ADR-049 S6, ruling D-S6.1): at the start of a control
/// job's command, the log line to print when this node holds no control
/// permit (`gate::control_permit`, which reads the answer's validity and
/// the promise); `None` when the command runs (not a control job's command,
/// `[swarm]` off, or a permit). The caller exits 0 after the line and
/// writes nothing.
pub fn control_job_gate(ws: &Path, name: &str, args: &[String]) -> Option<String> {
    let words = control_job_command(name, args)?;
    match super::gate::control_permit(ws) {
        Ok(_) => None,
        Err(r) => Some(format!("worker: not run ({}): {}", words.join(" "), r.text())),
    }
}

// ── shared databases on a worker (package S4) ──────────────────────────────

/// A shared database may not be written on this node (package S4): the
/// node is not the primary of the highest term it has seen. The one error
/// type of the refusal; package S4b replaces the command refusal with a
/// forward to `primary`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotPrimary {
    /// The primary the stored answer names, when it names one.
    pub primary: Option<String>,
    /// Code-owned words: why this node is not the writer.
    pub why: String,
}

impl std::fmt::Display for NotPrimary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.primary {
            Some(p) => write!(f, "this node is a worker; the primary is {p}: shared databases are read-only here, run the command there"),
            None => write!(f, "this node is not the primary ({}): shared databases are read-only here", self.why),
        }
    }
}

impl std::error::Error for NotPrimary {}

/// Whether this node may write the shared databases (package S4). The rule,
/// in one sentence: with `[swarm]` on, a node writes the shared databases
/// only while the decider's last stored answer (signature checked, for this
/// node, of the highest term it has seen) names this node, or names nobody
/// in a term in which this node was named; in every other case (another
/// node named, nobody named in a term this node was not named in, no
/// answer, an answer that cannot be read or verified) they are read-only.
/// The answer's validity does not take part: a primary whose validity ended
/// without a newer answer (the strict case) keeps writing its own copy, the
/// differences package S10 finds at its return; its sends are refused by the
/// permit (S3) and nothing it writes reaches another node (S5's sender
/// needs a permit). With `[swarm]` off: always allowed.
pub fn shared_writes(ws: &Path) -> std::result::Result<(), NotPrimary> {
    let local = match local_for(ws) {
        Ok(None) => return Ok(()),
        Ok(Some(l)) => l,
        Err(e) => return Err(NotPrimary { primary: None, why: format!("the [swarm] settings cannot be read: {e}") }),
    };
    shared_writes_with(ws, &local)
}

/// [`shared_writes`] with given settings (`[swarm]` on).
pub fn shared_writes_with(ws: &Path, local: &Local) -> std::result::Result<(), NotPrimary> {
    let no = |why: &str| NotPrimary { primary: None, why: why.to_string() };
    let stored = match load(ws) {
        Ok(Some(s)) => s,
        Ok(None) => return Err(no("no answer from the decider has been stored")),
        Err(_) => return Err(no("the stored answer cannot be read")),
    };
    writes_with_stored(local, &stored)
}

/// S4's rule for a given stored answer (`[swarm]` on): the rule the role
/// lock's holders apply to an answer before and after storing it.
pub fn writes_with_stored(local: &Local, stored: &StoredAnswer) -> std::result::Result<(), NotPrimary> {
    let no = |why: &str| NotPrimary { primary: None, why: why.to_string() };
    let a = verified(local, stored)?;
    match a.primary.as_deref() {
        Some(p) if p == local.node => Ok(()),
        Some(p) => Err(NotPrimary { primary: Some(p.to_string()), why: format!("the decider names {p} in term {}", a.term) }),
        None if stored.named_term == Some(a.term) => Ok(()),
        None => Err(no("the decider names nobody, and this node was not named in that term")),
    }
}

/// The stored answer as the validity-independent rules read it (S4's
/// rule, the clone receiver, the returning state, the role file, the clone
/// sender's peer list): its signature verifies with the decider's key for
/// this instance kind, it is for this node, and its term is the highest seen.
/// The one such reading; the validity-based one is `gate::evaluate` (every
/// permit).
pub fn verified(local: &Local, stored: &StoredAnswer) -> std::result::Result<swarm_proto::wire::Answer, NotPrimary> {
    let no = |why: &str| NotPrimary { primary: None, why: why.to_string() };
    if !swarm_proto::keys::valid_public_key(&local.cfg.decider_key) {
        return Err(no("[swarm] decider_key is not set to the decider's public key"));
    }
    let Ok(a) = swarm_proto::wire::open::<swarm_proto::wire::Answer>(&local.cfg.decider_key, local.instance, &stored.answer) else {
        return Err(no("the stored answer's signature does not verify with the decider's key"));
    };
    if a.to != local.node {
        return Err(no("the stored answer is for another node"));
    }
    if a.term < stored.highest_term {
        return Err(no("the stored answer's term is lower than the highest term seen"));
    }
    Ok(a)
}

/// Whether a settings text that cannot be parsed has `enabled = true` in a
/// `[swarm]` table (review L5): read line by line.
pub(crate) fn swarm_switch_on(text: &str) -> bool {
    let mut in_swarm = false;
    for line in text.lines() {
        let l = line.split('#').next().unwrap_or("").trim();
        if l.starts_with('[') {
            in_swarm = l.trim_start_matches('[').trim_end_matches(']').trim() == "swarm";
            continue;
        }
        if in_swarm {
            let compact: String = l.chars().filter(|c| !c.is_whitespace()).collect();
            if compact.starts_with("enabled=") && compact != "enabled=false" {
                return true;
            }
        }
    }
    false
}

/// The swarm settings of the workspace at `ws`, read once per process
/// (`None`: the swarm is off). A process reads its settings at start; a
/// change takes effect at its next start, as every other setting.
pub(crate) fn local_for(ws: &Path) -> Result<Option<Local>> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<std::path::PathBuf, Option<Local>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(v) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(ws) {
        return Ok(v.clone());
    }
    let v = match Local::load(ws) {
        Ok(l) => l.cfg.enabled.then_some(l),
        // Review L5: settings that cannot be parsed. With no `[swarm]` table
        // that turns the switch on, the swarm is off and nothing changes.
        Err(e) => match std::fs::read_to_string(ws.join("nucleus.toml")) {
            Ok(text) if !swarm_switch_on(&text) => None,
            _ => return Err(e),
        },
    };
    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(ws.to_path_buf(), v.clone());
    Ok(v)
}
