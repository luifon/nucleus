//! Whether a rollback target can supervise the files a candidate writes
//! (review r3 H1).
//!
//! The window supervisor and every recovery run the rollback target's
//! binary, not the candidate's. They read `window.json`, `txn.json`,
//! `settings.json` and the records that the candidate's install writes.
//! Before an install opens a window, it writes the exact files it is about
//! to write (and one rollback journal of each phase, with every optional
//! field set) into a probe directory and runs
//! `<target> generations accepts-state --dir <probe>`. The target reads each
//! file with its own strict readers (unknown fields are refused) and prints
//! `ok <protocol>`. The install opens a window only when the target prints
//! the same supervisor protocol ([`crate::store::PROTOCOL`]) and accepts
//! every file; otherwise it is refused unless the operator asks for an
//! install without a window.
//!
//! [`manifest`] lists the JSON keys of every persisted type. The test below
//! pins the manifest of each protocol in `tests/protocol/<n>.txt`, so a
//! change of a persisted format fails until the protocol number changes.

use crate::deps::{ServiceState, run_with_timeout};
use crate::install::{InstallPhase, InstallTxn};
use crate::reconcile::TableReport;
use crate::rollback::{DbAction, Phase, RollbackTxn, Step};
use crate::snapshot::{DbDiff, TableDiff};
use crate::store::{self, GenerationRecord, Layout, Owner, Reserve, SnapshotDb, SnapshotRef, SnapshotSet, SpaceBudget, State};
use crate::txn::{Op, Txn};
use crate::window::{CheckResult, Decision, Round, Status, Window};
use anyhow::{Context, Result, bail};
use nucleus_core::config::GenerationsConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long the target may take to read the probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// One file of a probe and the type that reads it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Window,
    Txn,
    Settings,
    State,
    Generation,
    SnapshotSet,
    Reserve,
    Owner,
}

/// `probe.json`: the protocol the writer speaks and the files to read.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    pub protocol: u32,
    pub files: Vec<(String, Kind)>,
}

/// Write `files` into `dir` with their `probe.json`.
pub fn write_probe(dir: &Path, files: &[(String, Kind, serde_json::Value)]) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    for (name, _, v) in files {
        store::write_json(&dir.join(name), v)?;
    }
    let p = Probe { protocol: store::PROTOCOL, files: files.iter().map(|(n, k, _)| (n.clone(), *k)).collect() };
    store::write_json(&dir.join("probe.json"), &p)
}

fn read_as<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<()> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str::<T>(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(())
}

/// `generations accepts-state --dir <dir>`: read every file of the probe
/// with this build's readers. Ok only when the probe's protocol is this
/// build's and every file parses.
pub fn read_probe(dir: &Path) -> Result<()> {
    let p: Probe = store::read_json(&dir.join("probe.json"))?.with_context(|| format!("{} has no probe.json", dir.display()))?;
    if p.protocol != store::PROTOCOL {
        bail!("the probe was written under supervisor protocol {}, this build speaks {}", p.protocol, store::PROTOCOL);
    }
    for (name, kind) in &p.files {
        if name.contains('/') || name.starts_with('.') {
            bail!("probe file name {name:?} is not a plain file name");
        }
        let path = dir.join(name);
        match kind {
            Kind::Window => {
                store::read_versioned::<Window>(&path)?;
            }
            Kind::Txn => {
                let t: Txn = store::read_versioned(&path)?.context("empty journal")?;
                if t.format != store::FORMAT {
                    bail!("{} has format {}, this build reads {}", path.display(), t.format, store::FORMAT);
                }
            }
            Kind::Settings => read_as::<GenerationsConfig>(&path)?,
            Kind::State => read_as::<State>(&path)?,
            Kind::Generation => read_as::<GenerationRecord>(&path)?,
            Kind::SnapshotSet => read_as::<SnapshotSet>(&path)?,
            Kind::Reserve => read_as::<Reserve>(&path)?,
            Kind::Owner => read_as::<Owner>(&path)?,
        }
    }
    Ok(())
}

/// Ok when generation `target` can supervise a window whose files are
/// `files`: it prints this supervisor protocol and accepts every file.
pub fn target_accepts(l: &Layout, target: u64, files: &[(String, Kind, serde_json::Value)]) -> std::result::Result<(), String> {
    let bin = l.gen_bin(target);
    match run_with_timeout(&bin, &["generations".into(), "protocol".into()], &l.root, Duration::from_secs(10)) {
        Ok(o) if o.ok && o.stdout.trim() == store::PROTOCOL.to_string() => {}
        Ok(o) if o.ok => {
            return Err(format!("generation {target} speaks supervisor protocol {:?}, this build {}", o.stdout.trim(), store::PROTOCOL));
        }
        Ok(_) | Err(_) => return Err(format!("generation {target} has no window supervisor (built before ADR-043)")),
    }
    let probe = match tempfile::Builder::new().prefix(".protocol-probe-").tempdir_in(&l.dir) {
        Ok(p) => p,
        Err(e) => return Err(format!("creating the protocol probe: {e}")),
    };
    if let Err(e) = write_probe(probe.path(), files) {
        return Err(format!("writing the protocol probe: {e:#}"));
    }
    let args = vec!["generations".into(), "accepts-state".into(), "--dir".into(), probe.path().to_string_lossy().into_owned()];
    match run_with_timeout(&bin, &args, &l.root, PROBE_TIMEOUT) {
        Ok(o) if o.ok && o.stdout.trim() == format!("ok {}", store::PROTOCOL) => Ok(()),
        Ok(o) => Err(format!(
            "generation {target} cannot read the files this build writes for its window: {}",
            if o.tail.trim().is_empty() { "no answer".to_string() } else { o.tail.trim().to_string() }
        )),
        Err(e) => Err(format!("generation {target} cannot read the files this build writes for its window: {e:#}")),
    }
}

/// The files an install writes, plus samples of the files a rollback of its
/// window writes, as a probe.
pub fn install_probe(
    cfg: &GenerationsConfig,
    window: &Window,
    journal: &Txn,
    state_after: &State,
    record: &GenerationRecord,
    root: &Path,
) -> Result<Vec<(String, Kind, serde_json::Value)>> {
    let mut files = vec![
        ("window.json".to_string(), Kind::Window, serde_json::to_value(window)?),
        ("txn-install.json".to_string(), Kind::Txn, serde_json::to_value(journal)?),
        ("settings.json".to_string(), Kind::Settings, serde_json::to_value(cfg)?),
        ("state.json".to_string(), Kind::State, serde_json::to_value(state_after)?),
        ("generation.json".to_string(), Kind::Generation, serde_json::to_value(record)?),
    ];
    for (name, kind, v) in samples(root, cfg) {
        if matches!(kind, Kind::Txn | Kind::SnapshotSet | Kind::Reserve | Kind::Owner | Kind::Window) {
            files.push((format!("sample-{name}"), kind, v));
        }
    }
    Ok(files)
}

/// One value of every persisted type, every optional field set and every
/// enum variant present.
pub fn samples(root: &Path, cfg: &GenerationsConfig) -> Vec<(String, Kind, serde_json::Value)> {
    let check = CheckResult { name: "self-test".into(), ok: false, detail: "detail".into() };
    let round = Round { started_at: 1, finished_at: 2, checks: vec![check] };
    let svc = ServiceState { label: "p.job".into(), resident: true, loaded: true, pid: Some(1), runs: 1, last_exit: Some(0) };
    let mut w = Window::new(2, 1, vec![2], 1, 60, 1);
    w.decision = Some(Decision::Keep);
    w.last_round = Some(round);
    w.ended_at = Some(2);
    w.outcome = Some("outcome".into());
    w.settings = Some(cfg.clone());
    w.service_baseline = Some(vec![svc]);
    w.service_boot = Some("boot".into());
    w.rollback_retry = Some("retry".into());
    w.rollback_retry_at = Some(3);
    w.status = Status::Open;
    let state = State { format: store::FORMAT, last_number: 2, installed: Some(2), known_good: Some(1) };
    let record = GenerationRecord {
        format: store::FORMAT,
        number: 2,
        version: "nucleus x".into(),
        built_at: Some("t".into()),
        source_rev: Some("r".into()),
        created_at: "t".into(),
        sha256: "00".into(),
        migrations: Some(BTreeMap::from([("memory/a.db".to_string(), vec![1, 2])])),
        adopted: false,
        installed_over: Some(1),
        snapshots: Some(SnapshotRef { stored_with: 1, databases: vec!["memory/a.db".into()] }),
        rolled_back_at: Some("t".into()),
        absent_before: vec!["memory/b.db".into()],
    };
    let install = |phase: InstallPhase| InstallTxn {
        generation: 2,
        previous: Some(1),
        state_after: state.clone(),
        window: Some(w.clone()),
        supersedes: Some("w-1-1".into()),
        phase,
        stopped: vec!["p.job".into()],
        exempt: vec![nucleus_core::restore_gate::GateProc { pid: 1, start: Some(1) }],
    };
    let restore = DbAction::Restore { db: "memory/a.db".into(), snapshot: PathBuf::from("/s/memory/a.db"), ledger: vec![1] };
    let remove = DbAction::Remove { db: "memory/b.db".into() };
    let diff = DbDiff {
        db: "memory/a.db".into(),
        tables: vec![TableDiff {
            table: "items".into(),
            added: 1,
            changed: 1,
            removed: 1,
            dropped_values: 1,
            dropped_columns: vec!["c".into()],
            note: Some("n".into()),
        }],
        note: Some("n".into()),
    };
    let rollback = |phase: Phase| RollbackTxn {
        target: 1,
        from: 2,
        chain: vec![2],
        reason: "reason".into(),
        window_id: Some("w-2-1".into()),
        phase,
        steps: vec![
            Step { action: restore.clone(), saved: Some("/r/memory/a.db".into()), saved_at: Some("t".into()), done: true },
            Step { action: remove.clone(), saved: None, saved_at: None, done: false },
        ],
        replaced_dir: Some("/r".into()),
        lost: vec![diff.clone()],
        stopped: vec!["p.job".into()],
        quiesced: true,
        terminated: vec!["pid 1".into()],
        epoch: Some(1),
        binary_done: true,
        confirmations_invalidated: Some(1),
        reconciled: Some(vec![TableReport { db: "memory/a.db".into(), table: "t".into(), marked_done: 1, receipts_copied: 1, held: vec!["k".into()], ..Default::default() }]),
        records_done: true,
    };
    let txn = |op: Op| Txn {
        format: store::FORMAT,
        protocol: store::PROTOCOL,
        id: "id".into(),
        started_at: "t".into(),
        root: root.to_path_buf(),
        settings: cfg.clone(),
        op,
    };
    let mut budget = SpaceBudget::default();
    budget.needs.insert(1, (PathBuf::from("/x"), 1));
    let reserve = Reserve { format: store::FORMAT, budget, files: vec![(PathBuf::from("/x/space-reserve"), 1, 1)], released: false };
    let snapshot_set = SnapshotSet {
        format: store::FORMAT,
        taken_at: "t".into(),
        stored_with: 1,
        for_generation: 2,
        databases: vec![SnapshotDb { db: "memory/a.db".into(), file: "memory/a.db".into(), ledger: vec![1], pending: vec![2], bytes: 1 }],
    };
    let owner = Owner { format: store::FORMAT, root: root.to_path_buf() };
    let v = |x: serde_json::Result<serde_json::Value>| x.expect("persisted types serialize");
    vec![
        ("window.json".into(), Kind::Window, v(serde_json::to_value(&w))),
        ("txn-install.json".into(), Kind::Txn, v(serde_json::to_value(txn(Op::Install(Box::new(install(InstallPhase::Applying))))))),
        ("txn-install-preparing.json".into(), Kind::Txn, v(serde_json::to_value(txn(Op::Install(Box::new(install(InstallPhase::Preparing))))))),
        ("txn-install-restarting.json".into(), Kind::Txn, v(serde_json::to_value(txn(Op::Install(Box::new(install(InstallPhase::Restarting))))))),
        ("txn-rollback-preparing.json".into(), Kind::Txn, v(serde_json::to_value(txn(Op::Rollback(Box::new(rollback(Phase::Preparing))))))),
        ("txn-rollback-applying.json".into(), Kind::Txn, v(serde_json::to_value(txn(Op::Rollback(Box::new(rollback(Phase::Applying))))))),
        ("txn-rollback-restarting.json".into(), Kind::Txn, v(serde_json::to_value(txn(Op::Rollback(Box::new(rollback(Phase::Restarting))))))),
        ("settings.json".into(), Kind::Settings, v(serde_json::to_value(cfg))),
        ("state.json".into(), Kind::State, v(serde_json::to_value(&state))),
        ("generation.json".into(), Kind::Generation, v(serde_json::to_value(&record))),
        ("snapshot.json".into(), Kind::SnapshotSet, v(serde_json::to_value(&snapshot_set))),
        ("reserve.json".into(), Kind::Reserve, v(serde_json::to_value(&reserve))),
        ("owner.json".into(), Kind::Owner, v(serde_json::to_value(&owner))),
    ]
}

/// The manifest lines (key paths, with the values of the tag fields) of one
/// file named `name` with the content `v`; [`manifest`] is the union over
/// every sample. A file on disk whose lines are all in a pinned manifest has
/// that protocol's format.
pub fn paths_of(name: &str, v: &serde_json::Value) -> std::collections::BTreeSet<String> {
    let mut lines = std::collections::BTreeSet::new();
    walk(name, v, &mut lines);
    lines
}

fn walk(prefix: &str, v: &serde_json::Value, out: &mut std::collections::BTreeSet<String>) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, x) in m {
                let p = format!("{prefix}.{k}");
                if matches!(k.as_str(), "kind" | "action" | "phase" | "status") {
                    if let Some(s) = x.as_str() {
                        out.insert(format!("{p}={s}"));
                    }
                }
                out.insert(p.clone());
                walk(&p, x, out);
            }
        }
        serde_json::Value::Array(a) => {
            for x in a {
                walk(&format!("{prefix}[]"), x, out);
            }
        }
        _ => {}
    }
}

/// Every JSON key path of every persisted type, one per line, sorted.
/// Values of the tag fields (`kind`, `action`, `phase`, `status`) are part
/// of the path, so a new variant changes the manifest too.
pub fn manifest() -> String {
    let mut lines = std::collections::BTreeSet::new();
    for (name, _, v) in samples(Path::new("/root"), &GenerationsConfig::default()) {
        walk(&name, &v, &mut lines);
    }
    let mut out = format!("protocol {}\n", store::PROTOCOL);
    for l in lines {
        out.push_str(&l);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A persisted format belongs to one protocol (review r3 H1). The
    /// manifest of the current protocol is pinned in
    /// `tests/protocol/<n>.txt`; a format change fails here until
    /// `store::PROTOCOL` is raised and a new file is written with
    /// `UPDATE_PROTOCOL_MANIFEST=1` (an existing file is never rewritten).
    #[test]
    fn r3_h1_the_persisted_formats_are_pinned_per_protocol() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/protocol");
        let file = dir.join(format!("{}.txt", store::PROTOCOL));
        let now = manifest();
        match std::fs::read_to_string(&file) {
            Ok(pinned) => assert_eq!(
                pinned,
                now,
                "the persisted formats of supervisor protocol {} changed: raise store::PROTOCOL and write tests/protocol/<new>.txt with UPDATE_PROTOCOL_MANIFEST=1",
                store::PROTOCOL
            ),
            Err(_) if std::env::var("UPDATE_PROTOCOL_MANIFEST").is_ok() => {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(&file, now).unwrap();
            }
            Err(e) => panic!("{} is missing ({e}); write it with UPDATE_PROTOCOL_MANIFEST=1", file.display()),
        }
    }

    /// ADR-049 C1 fix rounds H4 and H5: a window, a rollback journal of
    /// every phase, the settings, the state and the records of this build
    /// have exactly the key paths of supervisor protocol 3 (the pinned
    /// `tests/protocol/3.txt`); only the install journal differs. So a
    /// rollback to a protocol-3 build can write them under that number
    /// (`store::PREVIOUS_PROTOCOL`), and this build reads them back.
    #[test]
    fn c1_fix_a_window_and_a_rollback_journal_have_the_protocol_3_format() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/protocol");
        let three: std::collections::BTreeSet<String> =
            std::fs::read_to_string(dir.join("3.txt")).unwrap().lines().skip(1).map(str::to_string).collect();
        let mut checked = 0;
        for (name, _, v) in samples(Path::new("/root"), &GenerationsConfig::default()) {
            if name.starts_with("txn-install") {
                continue;
            }
            let now = paths_of(&name, &v);
            let then: std::collections::BTreeSet<String> = three.iter().filter(|l| l.starts_with(&format!("{name}."))).cloned().collect();
            assert_eq!(now, then, "{name} differs from protocol 3");
            checked += 1;
        }
        assert!(checked >= 10, "{checked}");
        assert_eq!(store::PREVIOUS_PROTOCOL, 3);
        // A protocol-3 window and rollback journal are read; an install
        // journal of protocol 3 is not.
        let t = tempfile::tempdir().unwrap();
        for (name, kind, mut v) in samples(t.path(), &GenerationsConfig::default()) {
            if !matches!(kind, Kind::Window | Kind::Txn) {
                continue;
            }
            v["protocol"] = serde_json::json!(3);
            let p = t.path().join(&name);
            store::write_json(&p, &v).unwrap();
            let read = match kind {
                Kind::Window => store::read_versioned::<Window>(&p).map(|_| ()),
                _ => store::read_versioned::<Txn>(&p).map(|_| ()),
            };
            assert_eq!(read.is_ok(), !name.starts_with("txn-install"), "{name}: {read:?}");
        }
    }

    #[test]
    fn r3_h1_a_probe_with_an_unknown_field_or_another_protocol_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let cfg = GenerationsConfig::default();
        let files = samples(t.path(), &cfg);
        let ok = t.path().join("ok");
        write_probe(&ok, &files).unwrap();
        read_probe(&ok).unwrap();

        // A newer writer added a field to the window.
        let mut newer = files.clone();
        newer[0].2.as_object_mut().unwrap().insert("added_later".into(), serde_json::json!(1));
        let d = t.path().join("newer");
        write_probe(&d, &newer).unwrap();
        let e = read_probe(&d).unwrap_err();
        assert!(format!("{e:#}").contains("added_later"), "{e:#}");

        // A newer setting inside the stored settings (the first round's
        // failure: `writer_stop_timeout` unknown to the previous build).
        let mut newer = files.clone();
        newer[5].2.as_object_mut().unwrap().insert("added_setting".into(), serde_json::json!("1s"));
        let d = t.path().join("setting");
        write_probe(&d, &newer).unwrap();
        assert!(read_probe(&d).is_err());

        // A journal of another protocol, and one without the field (protocol 2).
        let mut other = files.clone();
        other[1].2["protocol"] = serde_json::json!(store::PROTOCOL + 1);
        let d = t.path().join("other");
        write_probe(&d, &other).unwrap();
        assert!(format!("{:#}", read_probe(&d).unwrap_err()).contains("protocol"));
        let mut old = files.clone();
        old[1].2.as_object_mut().unwrap().remove("protocol");
        let d = t.path().join("old");
        write_probe(&d, &old).unwrap();
        assert!(format!("{:#}", read_probe(&d).unwrap_err()).contains("protocol 2 or earlier"));
    }
}
