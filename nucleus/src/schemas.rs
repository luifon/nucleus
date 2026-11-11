//! Every database the Rust services migrate, with its migration list
//! (ADR-043). `nucleus schema-versions` prints it; an install compares it
//! with each database's `schema_migrations` ledger to decide which
//! databases to snapshot; `nucleus self-test` rehearses the pending
//! migrations of each on a copy.
//!
//! A new database migrated by `nucleus_core::migrate` declares a `SCHEMA`
//! constant next to its migrations and is added here. The test below fails
//! when a `SCHEMA` constant in the workspace is missing from this list.
//!
//! `memory/whatsapp.db` is not here: the TypeScript WhatsApp bot owns its
//! schema and is deployed outside the generations (ADR-043 §1, footnote 3).

use nucleus_core::migrate::Schema;

pub const ALL: &[&Schema] = &[
    &nucleus_core::agent_msg::SCHEMA,
    &nucleus_core::chore_state::SCHEMA,
    &nucleus_core::session_index::SCHEMA,
    &nucleus_core::skill_learner::SCHEMA,
    &nucleus_core::tasks::SCHEMA,
    &nucleus_core::usage::schema::SCHEMA,
    &nucleus_core::vault::check::SCHEMA,
    &nucleus_core::vault::index::SCHEMA,
    &nucleus_core::work::store::SCHEMA,
    &reminders::store::SCHEMA,
    &discord::SCHEMA,
    &gmail::SCHEMA,
    &news_fetcher::store::SCHEMA,
    &nucleus_dashboard::CHAT_SCHEMA,
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `pub const SCHEMA: …Schema` declared in the workspace sources
    /// is in [`ALL`], and every database appears once.
    #[test]
    fn registry_lists_every_declared_schema() {
        let ws = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut declared = 0;
        let mut stack = vec![ws.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).unwrap() {
                let p = e.unwrap().path();
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                if p.is_dir() {
                    if !matches!(name.as_str(), "target" | "node_modules" | ".git" | "web" | "memory" | "generations") {
                        stack.push(p);
                    }
                } else if name.ends_with(".rs") && !p.ends_with("nucleus/src/schemas.rs") {
                    let text = std::fs::read_to_string(&p).unwrap();
                    declared += text.matches("pub const SCHEMA: crate::migrate::Schema").count();
                    declared += text.matches("pub const SCHEMA: nucleus_core::migrate::Schema").count();
                }
            }
        }
        assert_eq!(declared, ALL.len(), "a SCHEMA constant is missing from nucleus/src/schemas.rs (or listed twice)");
        let mut dbs: Vec<&str> = ALL.iter().map(|s| s.db).collect();
        dbs.sort_unstable();
        dbs.dedup();
        assert_eq!(dbs.len(), ALL.len(), "a database is listed twice");
    }
}
