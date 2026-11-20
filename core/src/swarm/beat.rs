//! Evidence for the self-check (decision D-S2.1): each job that the check
//! asks about records the wall time of its last successful run in a file
//! under `memory/swarm/beats/`. The reminder tick, the work tick, the
//! generations supervisor and the WhatsApp bot (while its connection is up,
//! `messaging/whatsapp/src/swarm_beat.ts`) write them.
//!
//! A beat is written only when the folder exists, which the reporter creates
//! when `[swarm] enabled` is on: with the setting off nothing is written.
//! The ages are wall-clock ages; they decide only whether the node reports
//! "working", never a permit (a wall-clock jump can make one report wrong,
//! never two nodes send at once).

use std::path::{Path, PathBuf};
use std::time::Duration;

/// The jobs whose runs the self-check reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Beat {
    RemindersTick,
    WorkTick,
    Generations,
    WhatsApp,
}

impl Beat {
    pub fn file_name(self) -> &'static str {
        match self {
            Beat::RemindersTick => "reminders-tick",
            Beat::WorkTick => "work-tick",
            Beat::Generations => "generations",
            Beat::WhatsApp => "whatsapp",
        }
    }
}

pub fn dir(ws: &Path) -> PathBuf {
    ws.join(super::BEATS_DIR)
}

/// Record that `beat` ran now. Nothing when the folder does not exist
/// (`[swarm]` off); a failure to write is ignored (a missing beat makes the
/// node report "not working", which is the safe direction).
pub fn record(ws: &Path, beat: Beat) {
    let d = dir(ws);
    if !d.is_dir() {
        return;
    }
    let tmp = d.join(format!(".{}.tmp", beat.file_name()));
    if std::fs::write(&tmp, swarm_proto::clock::wall_ms().to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, d.join(beat.file_name()));
    }
}

/// How long ago `beat` last ran, by the wall clock; None when it never did
/// or the file cannot be read.
pub fn age(ws: &Path, beat: Beat, now_wall_ms: i64) -> Option<Duration> {
    let text = std::fs::read_to_string(dir(ws).join(beat.file_name())).ok()?;
    let at: i64 = text.trim().parse().ok()?;
    // Review S2-03: a record dated more than 5 s after now (the wall clock
    // was set back) counts as no record, never as age 0.
    if at > now_wall_ms + 5_000 {
        return None;
    }
    Some(Duration::from_millis(now_wall_ms.saturating_sub(at).max(0) as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_beat_is_written_only_when_the_folder_exists() {
        let d = tempfile::tempdir().unwrap();
        record(d.path(), Beat::WorkTick);
        assert!(!d.path().join("memory").exists(), "[swarm] off: nothing written");
        std::fs::create_dir_all(dir(d.path())).unwrap();
        record(d.path(), Beat::WorkTick);
        let now = swarm_proto::clock::wall_ms();
        assert!(age(d.path(), Beat::WorkTick, now + 5000).unwrap() >= Duration::from_secs(5));
        assert_eq!(age(d.path(), Beat::WhatsApp, now), None);
    }
}
