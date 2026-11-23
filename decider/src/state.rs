//! The decider's state file (assumption A3).
//!
//! One JSON file: the term, the primary, whether it is withdrawn, the list in
//! effect, the time of the last answer that named the primary to itself, the
//! last accepted report number of each node (the replay check across a
//! restart) and the history of changes (bounded). It holds node names,
//! public keys, closed problem kinds and identities, numbers and times only.
//!
//! [`store`] writes a temporary file in the same folder, flushes it, renames
//! it over the state file and flushes the folder, so that after a crash the
//! file is either the old state or the new one. The server stores before it
//! sends an answer. A file that is missing, cannot be read or was written by
//! a newer format makes the decider name nobody ([`Load`]); only the
//! operator's `init` creates a new one.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use swarm_proto::wire::{Change, HistoryEntry, NodeKey, Note};

/// The format this build writes. Format 1 (the build before review S1-01)
/// is read too: it has no stored validity, so the hold after a start uses
/// the bound (`rule::MAX_VALIDITY`).
// Format 4 stores minimal numeric problem identities, never full reports.
// Older binaries refuse it; rollback requires the explicit operator procedure.
pub const FORMAT: u32 = 4;
/// History entries kept.
pub const HISTORY_MAX: usize = 1000;

/// A time on the decider's clocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub boot_id: Option<String>,
    pub boot_ms: u64,
    pub wall_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateFile {
    pub format: u32,
    pub term: u64,
    pub primary: Option<String>,
    pub withdrawn: bool,
    pub list: Vec<NodeKey>,
    /// T: the last answer that named the primary to the primary itself.
    pub last_answer_to_primary: Option<Stamp>,
    /// The validity and grace that answer was given with (review S1-01),
    /// milliseconds; written with T before the answer is sent.
    #[serde(default)]
    pub held_validity_ms: Option<u64>,
    #[serde(default)]
    pub held_grace_ms: Option<u64>,
    /// Review S2b-01r: the nodes the last list change added, the version
    /// before it, and when they may be named (with this machine's boot).
    #[serde(default)]
    pub new_nodes: Vec<String>,
    #[serde(default)]
    pub new_nodes_prev_version: Option<String>,
    #[serde(default)]
    pub new_nodes_until: Option<Stamp>,
    /// Reports are in memory only. Older format-3 report bodies are ignored on load.
    #[serde(skip)]
    pub observations: Vec<swarm_proto::wire::Observation>,
    #[serde(default)]
    pub notice_problems: Vec<NoticeProblem>,
    #[serde(default)]
    pub approval_review: Option<swarm_proto::wire::ApprovalReview>,
    #[serde(default)]
    pub last_working_wall: Option<i64>,
    #[serde(default)]
    pub last_working_key: Option<String>,
    pub seqs: BTreeMap<String, u64>,
    pub history: Vec<HistoryEntry>,
}

/// Minimal durable notice state: node names, closed reason words, numbers and times.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeProblem {
    pub node: String,
    pub kind: String,
    pub seq: u64,
    pub key: String,
    pub since_wall: i64,
    pub clear_since_wall: Option<i64>,
    #[serde(default)]
    pub last_clear_wall: Option<i64>,
}

/// The result of reading the state file.
#[derive(Debug)]
pub enum Load {
    Ok(StateFile),
    Missing,
    Damaged(String),
    Newer(u32),
}

impl Load {
    /// The note an answer carries when the state is not usable.
    pub fn note(&self) -> Option<Note> {
        match self {
            Load::Ok(_) => None,
            Load::Missing => Some(Note::StateMissing),
            Load::Damaged(_) => Some(Note::StateDamaged),
            Load::Newer(_) => Some(Note::StateNewer),
        }
    }
}

pub fn load(path: &Path) -> Load {
    load_any(path)
}

fn load_any(path: &Path) -> Load {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Load::Missing,
        Err(e) => return Load::Damaged(e.to_string()),
    };
    #[derive(Deserialize)]
    struct Format {
        format: u32,
    }
    match serde_json::from_str::<Format>(&text) {
        Ok(f) if f.format > FORMAT => return Load::Newer(f.format),
        Ok(f) if f.format < 1 => return Load::Damaged(format!("unknown format {}", f.format)),
        Ok(_) => {}
        Err(e) => return Load::Damaged(e.to_string()),
    }
    match serde_json::from_str::<StateFile>(&text) {
        Ok(mut s) => {
            // Explicit format-3 migration: retain only durable numeric
            // identities, never retain the old serialized report bodies.
            if s.format == 3 {
                let old: serde_json::Value = serde_json::from_str(&text).expect("parsed state");
                if let Some(rows) = old.get("observations").and_then(|v| v.as_array()) {
                    for value in rows {
                        let Ok(o) =
                            serde_json::from_value::<swarm_proto::wire::Observation>(value.clone())
                        else {
                            return Load::Damaged("format-3 observation".into());
                        };
                        if !s.list.iter().any(|n| n.name == o.report.node) {
                            continue;
                        }
                        for p in o.problems {
                            if let Some(seq) = p
                                .key
                                .strip_prefix(&format!("{}:", o.report.node))
                                .and_then(|v| v.parse::<u64>().ok())
                            {
                                s.notice_problems.push(NoticeProblem {
                                    node: o.report.node.clone(),
                                    kind: p.kind.word().into(),
                                    seq,
                                    key: p.key,
                                    since_wall: p.since_wall,
                                    clear_since_wall: None,
                                    last_clear_wall: None,
                                });
                            } else {
                                return Load::Damaged("format-3 problem identity".into());
                            }
                        }
                        if let Some(since) = o.down_since_wall {
                            s.notice_problems.push(NoticeProblem {
                                node: o.report.node.clone(),
                                kind: "first-down".into(),
                                seq: o.report.seq,
                                key: format!("{}:{}", o.report.node, o.report.seq),
                                since_wall: since,
                                clear_since_wall: None,
                                last_clear_wall: None,
                            });
                        }
                        if let (Some(since), Some(id)) =
                            (o.return_since_wall, o.report.operator.return_id)
                        {
                            if id.split_once('-').is_some_and(|(a, b)| {
                                a.parse::<u64>().is_ok() && b.parse::<i64>().is_ok()
                            }) {
                                s.notice_problems.push(NoticeProblem {
                                    node: o.report.node,
                                    kind: "blocked".into(),
                                    seq: o.report.seq,
                                    key: id,
                                    since_wall: since,
                                    clear_since_wall: None,
                                    last_clear_wall: None,
                                });
                            }
                        }
                    }
                }
            }
            Load::Ok(s)
        }
        Err(e) => Load::Damaged(e.to_string()),
    }
}

/// Write `state` to `path`: a temporary file, flushed, renamed, the folder
/// flushed.
pub fn store(path: &Path, state: &StateFile) -> std::io::Result<()> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = dir.join(format!(
        ".{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("state")
    ));
    if state.format > FORMAT {
        return Err(std::io::Error::other(
            "refusing to overwrite newer decider state",
        ));
    }
    // Loading an older format is supported, but every write upgrades its
    // label so an old binary cannot later erase the durable notice keys.
    let mut current = state.clone();
    current.format = FORMAT;
    let text = serde_json::to_vec(&current).map_err(std::io::Error::other)?;
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&text)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(dir)?.sync_all()
}

/// A new state file for `list` (the operator's `init`). `term_floor`: the
/// first term is above it (after a lost state file, a value above every term
/// a node has seen). Refuses to replace an existing file.
pub fn init(path: &Path, list: &[NodeKey], term_floor: u64, wall_ms: i64) -> Result<(), String> {
    if std::fs::symlink_metadata(path).is_ok() {
        return Err(format!(
            "{} exists; init never replaces a state file",
            path.display()
        ));
    }
    let state = StateFile {
        format: FORMAT,
        term: term_floor,
        primary: None,
        withdrawn: false,
        list: list.to_vec(),
        last_answer_to_primary: None,
        held_validity_ms: None,
        held_grace_ms: None,
        new_nodes: Vec::new(),
        new_nodes_prev_version: None,
        new_nodes_until: None,
        observations: Vec::new(),
        notice_problems: Vec::new(),
        approval_review: None,
        last_working_wall: None,
        last_working_key: None,
        seqs: BTreeMap::new(),
        history: vec![HistoryEntry {
            term: term_floor,
            primary: None,
            at_wall: wall_ms,
            change: Change::Init,
            restart: false,
        }],
    };
    store(path, &state).map_err(|e| format!("writing {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_damaged_and_newer_files_are_named() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("state.json");
        assert!(matches!(load(&p), Load::Missing));
        std::fs::write(&p, "{not json").unwrap();
        assert!(matches!(load(&p), Load::Damaged(_)));
        std::fs::write(&p, r#"{"format": 5, "anything": 1}"#).unwrap();
        assert!(matches!(load(&p), Load::Newer(5)));
        std::fs::write(&p, r#"{"format": 1, "term": "x"}"#).unwrap();
        assert!(matches!(load(&p), Load::Damaged(_)));
        assert_eq!(Load::Missing.note(), Some(Note::StateMissing));
    }

    #[test]
    fn saving_an_older_state_upgrades_its_label_without_losing_notice_identity() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("state.json");
        init(&path, &[], 0, 1).unwrap();
        let Load::Ok(mut state) = load(&path) else {
            panic!()
        };
        state.last_working_key = Some("node-a:9".into());
        for old in [1, 2] {
            state.format = old;
            store(&path, &state).unwrap();
            let Load::Ok(saved) = load(&path) else {
                panic!()
            };
            assert_eq!(saved.format, FORMAT);
            assert_eq!(saved.last_working_key, state.last_working_key);
        }
        state.format = FORMAT + 1;
        assert!(store(&path, &state).is_err());
    }

    #[test]
    fn init_writes_once_and_store_replaces_whole() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("state.json");
        let list = vec![NodeKey {
            name: "a".into(),
            public_key: "k".into(),
        }];
        init(&p, &list, 7, 1).unwrap();
        assert!(init(&p, &list, 0, 1).is_err());
        let Load::Ok(mut s) = load(&p) else { panic!() };
        assert_eq!(
            (s.term, s.primary.as_deref(), s.history.len()),
            (7, None, 1)
        );
        s.term = 8;
        s.primary = Some("a".into());
        store(&p, &s).unwrap();
        let Load::Ok(back) = load(&p) else { panic!() };
        assert_eq!(back, s);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!d.path().join(".state.json.tmp").exists());
    }
}
