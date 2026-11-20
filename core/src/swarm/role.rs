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
    let tmp = dir.join(format!(".{}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("file")));
    {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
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

/// The node's role from the stored answer, now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// `[swarm]` is off: every node acts as today.
    Off,
    /// The stored answer names this node and is still valid.
    Primary { term: u64, remaining: Duration },
    /// The stored answer names another node or nobody, or has expired, or
    /// cannot be used; `primary` as the answer says, when it is usable.
    NotPrimary { primary: Option<String>, term: u64, why: super::gate::Refusal },
}

/// The role, with the machine's clocks.
pub fn role(ws: &Path) -> Role {
    match Local::load(ws) {
        Ok(l) if !l.cfg.enabled => Role::Off,
        Ok(l) => super::gate::role_with(ws, &l, &swarm_proto::clock::SystemClock),
        Err(_) => Role::NotPrimary { primary: None, term: 0, why: super::gate::Refusal::Settings },
    }
}

/// Whether this node is the primary now (ADR-049 §3.8). With `[swarm]` off
/// always true, as before the takeover half. With it on: true only while the
/// stored answer names this node and is still valid. Settings that cannot be
/// read count as "not primary".
pub fn is_primary(ws: &Path) -> bool {
    matches!(role(ws), Role::Off | Role::Primary { .. })
}
