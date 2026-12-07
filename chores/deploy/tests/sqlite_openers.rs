use std::path::{Path, PathBuf};
#[test]
fn every_direct_sqlite_opener_has_a_gate_or_an_explicit_reason() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // Every writer: a Rust file that opens SQLite itself either goes
    // through the gate or is on this list with its reason.
    let direct: &[(&str, &str)] = &[
        ("core/src/db.rs", "admit_db"),                // the gated opener every store uses
        ("core/src/credential_scan/redact.rs", "db::admit"), // redaction writes: the gates and the schema fence (ADR-049 C1 fix round M3)
        ("core/src/migrate.rs", "immutable"), // the schema fence's own read of the ledger, without writing
        ("chores/generations/src/install.rs", "SQLITE_OPEN_READ_ONLY"), // the installer reads tasks.db's workers
        ("chores/generations/src/checkpoint.rs", "SQLITE_OPEN_READ_ONLY"), // verifies only the private, detached checkpoint copy
        (
            "tools/hooks/delete-guard/src/dryrun.rs",
            "SQLITE_OPEN_READ_ONLY",
        ), // lists what a delete would remove
        ("core/src/attention/transfer.rs", "db::admit"), // the export's lock and copy, after the gates; it writes only the new copy
        ("chores/backup/src/sqlite.rs", "backup"), // copies into a snapshot; writes only the copy
        ("core/src/attention/backup.rs", "SQLITE_OPEN_READ_ONLY"), // the integrity check of a backup copy reads only that copy (ADR-051)
        ("chores/generations/src/schema.rs", "restore"), // ADR-043, under the gate it holds
        ("chores/generations/src/snapshot.rs", "restore"),
        ("chores/generations/src/reconcile.rs", "restore"),
    ];
    let pat = [
        "SqliteConnectOptions",
        "Connection::open",
        "SqliteConnection::connect",
        "SqlitePool::connect",
    ];
    for f in nucleus_core::source_scan::workspace_sources(&repo) {
        let rel = f
            .strip_prefix(&repo)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text =
            nucleus_core::source_scan::production(&std::fs::read_to_string(&f).unwrap()).unwrap();
        if !pat.iter().any(|p| text.contains(p)) {
            continue;
        }
        let entry = direct.iter().find(|(p, _)| *p == rel);
        assert!(entry.is_some(), "{rel} opens SQLite without nucleus_core::db: route it through db::open (the gate) or decide it here");
        let (_, must) = entry.unwrap();
        assert!(text.contains(must), "{rel} no longer contains `{must}`");
    }
    // The WhatsApp package opens its databases only through openGatedDb
    // or read-only.
    for f in walk(&repo.join("messaging/whatsapp/src")) {
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        if !name.ends_with(".ts") || name.ends_with(".test.ts") {
            continue;
        }
        let text = std::fs::read_to_string(&f).unwrap();
        for (i, line) in text.lines().enumerate() {
            if line.contains("new DatabaseSync(") {
                assert!(
                    name == "restore_gate.ts" || line.contains("readOnly: true"),
                    "{name}:{}: open it through openGatedDb",
                    i + 1
                );
            }
        }
    }
}

fn walk(d: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(d) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}
