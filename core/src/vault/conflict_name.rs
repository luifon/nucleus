//! Recognize sync-conflict copies for vault checking.

use regex::Regex;
use std::{path::{Path, PathBuf}, sync::LazyLock};

static CONFLICT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<stem>.+)\.sync-conflict-(?P<d>\d{8})-(?P<t>\d{6})-(?P<dev>[A-Za-z0-9]{7})(?P<ext>\.[^/.]+)?$")
        .expect("conflict regex")
});

/// A parsed Syncthing conflict file name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictName {
    /// The note's path (same folder, the name without the conflict part).
    pub original: String,
    /// When Syncthing recorded the conflict (`YYYYMMDD-HHMMSS`, local time of
    /// the machine that made the copy).
    pub stamp: String,
    /// The first characters of the device ID whose version lost.
    pub device: String,
}

/// Parse a vault-relative path; `None` for an ordinary file.
pub fn parse_name(rel: &str) -> Option<ConflictName> {
    let (dir, file) = match rel.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, rel),
    };
    let c = CONFLICT_RE.captures(file)?;
    let name = format!("{}{}", &c["stem"], c.name("ext").map(|m| m.as_str()).unwrap_or(""));
    Some(ConflictName {
        original: match dir {
            Some(d) => format!("{d}/{name}"),
            None => name,
        },
        stamp: format!("{}-{}", &c["d"], &c["t"]),
        device: c["dev"].to_string(),
    })
}

pub fn is_conflict_file(rel: &str) -> bool {
    parse_name(rel).is_some()
}

pub fn original_raw(raw_rel: &Path) -> Option<PathBuf> {
    let file = raw_rel.file_name()?.to_str()?;
    let c = parse_name(file)?;
    Some(match raw_rel.parent() {
        Some(p) => p.join(c.original),
        None => PathBuf::from(c.original),
    })
}
