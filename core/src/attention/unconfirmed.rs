//! Changes the Mac sent to the homelab without getting an answer
//! (ADR-051, "Operation ids and the three outcomes").
//!
//! Before the Mac sends a change other than an add, it writes a record
//! `<state_dir>/unconfirmed/<op id>.json` (a private folder of the Mac's
//! workspace, not the synced folder). A definite answer (applied, or not
//! applied) deletes it. When the call ends without an answer, the record
//! stays: every later read sends its id to the homelab, which answers
//! `applied` or records the id as given up and answers `not_applied`. The
//! answer is written into the record and shown in every read for
//! [`SHOW_RESOLVED_FOR`], then the record is deleted. An add is not
//! recorded here: its pending file carries its operation id.
use super::ops::Resolution;
use super::pending::{private_dir, sync_dir, write_private};
use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// How long a change whose outcome became known stays in the reads.
pub const SHOW_RESOLVED_FOR: TimeDelta = TimeDelta::hours(24);

/// One change without a confirmed outcome.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Record {
    /// Always 1; marks the file format.
    pub needs_me_unconfirmed: u32,
    pub op_id: String,
    /// The command and its arguments as sent (without the operation id).
    pub args: Vec<String>,
    /// When the Mac sent it (RFC 3339, UTC).
    pub made_at: String,
    /// Why the outcome is not known (set when the call ended).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The homelab's answer, once known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<Resolution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
}

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

impl Record {
    pub fn new(op_id: &str, args: &[String], now: DateTime<Utc>) -> Self {
        Self {
            needs_me_unconfirmed: 1,
            op_id: op_id.to_owned(),
            args: args.to_vec(),
            made_at: stamp(now),
            reason: None,
            resolution: None,
            resolved_at: None,
        }
    }

    /// Whether the homelab answered for it.
    pub fn is_resolved(&self) -> bool {
        self.resolution.as_ref().is_some_and(|r| r.outcome != "unknown")
    }
}

/// The folder of the records.
#[derive(Clone, Debug)]
pub struct Unconfirmed {
    pub dir: PathBuf,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 100 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

impl Unconfirmed {
    pub fn new(state_dir: &Path) -> Self {
        Self { dir: state_dir.join("unconfirmed") }
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        anyhow::ensure!(valid_id(id), "not an operation id: {id:?}");
        Ok(self.dir.join(format!("{id}.json")))
    }

    /// Write (or replace) `record`, durably.
    pub fn keep(&self, record: &Record) -> Result<()> {
        private_dir(&self.dir)?;
        self.path(&record.op_id)?;
        write_private(&self.dir, &format!("{}.json", record.op_id), &serde_json::to_vec_pretty(record)?)?;
        Ok(())
    }

    /// Delete the record of `id`; a record already gone is fine.
    pub fn forget(&self, id: &str) -> Result<()> {
        let path = self.path(id)?;
        match std::fs::remove_file(&path) {
            Ok(()) => sync_dir(&self.dir),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("deleting {}", path.display())),
        }
    }

    /// Every record, oldest first. A file that cannot be read is skipped
    /// with a warning (it is left in place for a person to look at).
    pub fn all(&self) -> Result<Vec<Record>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.dir.display())),
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(id) = name.strip_suffix(".json") else { continue };
            if !valid_id(id) {
                continue;
            }
            match std::fs::read(entry.path()).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice::<Record>(&b)?)) {
                Ok(record) if record.op_id == id => out.push(record),
                Ok(_) => tracing::warn!(file = name, "an unconfirmed-change record names another id"),
                Err(e) => tracing::warn!(file = name, err = %format!("{e:#}"), "reading an unconfirmed-change record"),
            }
        }
        out.sort_by(|a, b| (&a.made_at, &a.op_id).cmp(&(&b.made_at, &b.op_id)));
        Ok(out)
    }

    /// The ids whose outcome is still unknown.
    pub fn open_ids(&self) -> Result<Vec<String>> {
        Ok(self.all()?.into_iter().filter(|r| !r.is_resolved()).map(|r| r.op_id).collect())
    }

    /// Store the answers in `resolutions` (an `unknown` answer changes
    /// nothing), delete records resolved longer than [`SHOW_RESOLVED_FOR`]
    /// ago, and return the records to show.
    pub fn settle(&self, resolutions: &[Resolution], now: DateTime<Utc>) -> Result<Vec<Record>> {
        let mut shown = Vec::new();
        for mut record in self.all()? {
            if !record.is_resolved() {
                if let Some(found) = resolutions.iter().find(|r| r.op_id == record.op_id && r.outcome != "unknown") {
                    record.resolution = Some(found.clone());
                    record.resolved_at = Some(stamp(now));
                    self.keep(&record)?;
                }
            }
            let expired = record
                .resolved_at
                .as_deref()
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                .is_some_and(|at| now - at.to_utc() >= SHOW_RESOLVED_FOR);
            if expired {
                self.forget(&record.op_id)?;
            } else {
                shown.push(record);
            }
        }
        Ok(shown)
    }
}
