//! Which databases the primary clones to every worker and which belong to
//! one machine (ADR-049 §2.4, packages S4 and S5): the one list.
//!
//! - **shared**: the primary writes it; package S5 clones it to every
//!   worker every few seconds; on a worker it opens read-only
//!   (`crate::db`, [`super::role::shared_writes`]); a command that writes
//!   it is forwarded to the primary or refused ([`super::forward`]).
//! - **per machine**: every node writes its own; never cloned, never made
//!   read-only by the role. Each has a written reason.
//!
//! Every database registered in `nucleus/src/schemas.rs` and every database
//! path of the WhatsApp package must be in this list: a test there and one
//! here fail when a new store is added without a kind.

use std::path::Path;

/// The kind of a database of the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The primary's copy is cloned to every worker; read-only there.
    Shared,
    /// Each machine keeps its own (the reason).
    Machine(&'static str),
}

/// One database: its path relative to the workspace root and its kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Store {
    pub db: &'static str,
    pub kind: Kind,
}

const fn shared(db: &'static str) -> Store {
    Store { db, kind: Kind::Shared }
}

const fn machine(db: &'static str, why: &'static str) -> Store {
    Store { db, kind: Kind::Machine(why) }
}

/// Every database of the workspace with its kind.
pub const STORES: &[Store] = &[
    // The control plane's state: written by the control jobs, the bots and
    // the operator's commands on the primary.
    shared("memory/agent_messages.db"),
    shared("memory/attention.db"),
    shared("memory/chat.db"),
    shared("memory/chore_state.db"),
    shared("memory/discord.db"),
    shared("memory/documents.db"),
    shared("memory/gmail.db"),
    shared("memory/intake.db"),
    shared("memory/jobs.db"),
    // The table of models (package C6): written by the daily models check
    // and the recommendation channel of a reminder fire, read by the
    // dashboard; control-plane state.
    shared("memory/models.db"),
    shared("memory/news.db"),
    shared("memory/reminders.db"),
    shared("memory/services.db"),
    shared("memory/skill_learner.db"),
    shared("memory/tasks.db"),
    shared("memory/vault_check.db"),
    shared("memory/whatsapp.db"),
    shared("memory/work.db"),
    // Per machine.
    machine("memory/approvals.db", "its rows carry MACs under this machine's approvals key (ruling D-S5.3)"),
    machine("memory/reminder-commands.db", "its rows carry MACs under this machine's approvals key (ruling D-S5.3)"),
    machine("memory/backup_offsite.db", "this machine's own off-site backup observations"),
    machine("memory/broker_waits.db", "the login broker runs on each machine (ADR-045)"),
    machine("memory/machine_state.db", "this machine's job watermarks (backup, vault sync)"),
    machine("memory/session_index.db", "the index of this machine's own session transcripts"),
    machine("memory/swarm.db", "this node's own record of the clones it sent and received (package S5)"),
    machine(
        "memory/usage.db",
        "built from this machine's own session transcripts and logs (ADR-034); its limit readings are about the account but written where the session ran, and a shared copy would refuse a worker's readings",
    ),
    machine("memory/vault_index.db", "built from this machine's copy of the vault"),
    machine("memory/vault_sync.db", "this machine's vault sync ledger and conflicts"),
    machine("messaging/whatsapp/auth/bot.guard.db", "S9: process ownership of this machine's resident bot, beside its private device credentials"),
    machine("messaging/whatsapp/auth/device.guard.db", "S9: exclusive use of this machine's device; the SQLite lock releases on process death"),
];

/// The store whose path is `db` (relative, `memory/<file>`).
pub fn store(db: &str) -> Option<&'static Store> {
    STORES.iter().find(|s| s.db == db)
}

/// The kind of the database at `path` (absolute or relative), by its file
/// name under a `memory/` folder; `None` for a file that is not in the list
/// or not directly under `memory/`.
pub fn kind_of(path: &Path) -> Option<Kind> {
    let name = path.file_name()?.to_str()?;
    let parent = path.parent()?.file_name()?.to_str()?;
    if parent != "memory" {
        return STORES.iter().find(|s| matches!(s.kind, Kind::Machine(_)) && path.ends_with(s.db)).map(|s|s.kind);
    }
    store(&format!("memory/{name}")).map(|s| s.kind)
}

/// Whether the database at `path` is a shared database.
pub fn is_shared(path: &Path) -> bool {
    kind_of(path) == Some(Kind::Shared)
}

/// The file names of the shared databases (`reminders.db`, …), in order.
pub fn shared_names() -> impl Iterator<Item = &'static str> {
    STORES.iter().filter(|s| s.kind == Kind::Shared).filter_map(|s| s.db.strip_prefix("memory/"))
}

/// A shared database's file name, checked against the list (package S5:
/// the receiver accepts only these, never a path from the sender).
pub fn shared_name(name: &str) -> Option<&'static str> {
    shared_names().find(|n| *n == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_store_has_one_entry_and_every_machine_store_a_reason() {
        let mut seen = std::collections::HashSet::new();
        for s in STORES {
            assert!((s.db.starts_with("memory/") || s.db.starts_with("messaging/whatsapp/auth/")) && s.db.ends_with(".db"), "{}", s.db);
            assert!(seen.insert(s.db), "{} listed twice", s.db);
            if let Kind::Machine(why) = s.kind {
                assert!(why.len() > 10, "{}: a reason", s.db);
            }
        }
    }

    /// Every database path the WhatsApp package names is in the list.
    #[test]
    fn every_typescript_database_is_classified() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../messaging/whatsapp/src");
        let mut found = std::collections::BTreeSet::new();
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().and_then(|x| x.to_str()) != Some("ts") || p.to_string_lossy().ends_with(".test.ts") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            let mut rest = text.as_str();
            while let Some(i) = rest.find("memory/") {
                let tail = &rest[i..];
                let end = tail.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'))).unwrap_or(tail.len());
                let word = tail[..end].trim_end_matches('.');
                if word.ends_with(".db") && word.matches('/').count() == 1 {
                    found.insert(word.to_string());
                }
                rest = &tail[end.max(1)..];
            }
        }
        assert!(found.contains("memory/whatsapp.db"), "{found:?}");
        for db in &found {
            assert!(store(db).is_some(), "{db} (a WhatsApp database) has no kind in swarm/shared.rs");
        }
    }

    #[test]
    fn kinds_and_names() {
        assert_eq!(kind_of(Path::new("/x/memory/reminders.db")), Some(Kind::Shared));
        assert!(matches!(kind_of(Path::new("/x/memory/approvals.db")), Some(Kind::Machine(_))));
        assert_eq!(kind_of(Path::new("/x/other/reminders.db")), None);
        assert_eq!(shared_name("tasks.db"), Some("tasks.db"));
        assert_eq!(shared_name("approvals.db"), None);
        assert_eq!(shared_name("../tasks.db"), None);
    }
}
