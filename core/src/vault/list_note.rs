//! A folder's list note: the note that lists or explains the other notes of
//! its folder.
//!
//! The vault's naming rule of 2026-12-10: a list note is named
//! `<folder words> index.md` (`Inbox index.md`, `Nucleus index.md`), because
//! many notes named `README.md` or `index.md` cannot be told apart in
//! Obsidian. Older list notes keep the names `README.md` and `index.md`
//! until they are renamed, so every reader accepts all three forms. A note
//! that Nucleus writes is never named `README.md` or `index.md`.
//!
//! The WhatsApp brain dump has the same rules in
//! `messaging/whatsapp/src/vault_list_note.ts`; change both together.

use std::path::Path;

/// True when `stem` (a file name without `.md`) names a list note:
/// `README`, `index`, or a name that ends in ` index`. Letter case is
/// ignored.
pub fn is_list_stem(stem: &str) -> bool {
    let lower = stem.to_lowercase();
    lower == "readme" || lower == "index" || (lower.ends_with(" index") && lower.trim() != "index")
}

/// True when `file_name` names a list note: `README.md`, `index.md`, or a
/// name that ends in ` index.md`. Letter case is ignored.
pub fn is_list_note(file_name: &str) -> bool {
    file_name.to_lowercase().strip_suffix(".md").is_some_and(is_list_stem)
}

/// True for the two old names, `README.md` and `index.md` (any letter case).
fn is_old_name(file_name: &str) -> bool {
    let lower = file_name.to_lowercase();
    lower == "readme.md" || lower == "index.md"
}

/// The words of a folder name: a leading PARA number (`0-` to `9-`) is
/// removed and hyphens become spaces (`0-Inbox` → `Inbox`, `Main-Notes` →
/// `Main Notes`, `Side-Work` → `Side Work`).
pub fn folder_words(folder_name: &str) -> String {
    let b = folder_name.as_bytes();
    let rest = if b.len() > 2 && b[0].is_ascii_digit() && b[1] == b'-' { &folder_name[2..] } else { folder_name };
    rest.replace('-', " ").trim().to_string()
}

/// The name of a new list note of the folder named `folder_name`:
/// `<folder words> index.md`.
pub fn list_note_name(folder_name: &str) -> String {
    let words = folder_words(folder_name);
    if words.is_empty() {
        "index.md".to_string()
    } else {
        format!("{words} index.md")
    }
}

/// The list note directly in `dir`, if it has one. With more than one, the
/// order is: `<folder words> index.md`, another `* index.md`, `index.md`,
/// `README.md`; names of one rank by name.
pub fn existing_list_note(dir: &Path) -> Option<String> {
    let entries = std::fs::read_dir(dir).ok()?;
    let own = dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| list_note_name(n).to_lowercase());
    let mut found: Vec<(u8, String)> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| is_list_note(name))
        .map(|name| {
            let lower = name.to_lowercase();
            let rank = if own.as_deref() == Some(lower.as_str()) {
                0
            } else if !is_old_name(&name) {
                1
            } else if lower == "index.md" {
                2
            } else {
                3
            };
            (rank, name)
        })
        .collect();
    found.sort();
    found.into_iter().next().map(|(_, name)| name)
}

/// The file name a writer uses for a note it was asked to write as `leaf`
/// in the folder `dir`. A name that is not a list-note name is returned
/// unchanged. For a list-note name: the folder's existing list note under
/// any of its names (so a folder never gets a second one), else
/// `<folder words> index.md` for the old names `README.md` and `index.md`,
/// else `leaf` itself (it already has the new form).
pub fn leaf_for(dir: &Path, leaf: &str) -> String {
    if !is_list_note(leaf) {
        return leaf.to_string();
    }
    if let Some(existing) = existing_list_note(dir) {
        return existing;
    }
    if is_old_name(leaf) {
        let folder = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        return list_note_name(folder);
    }
    leaf.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_note_names_old_and_new() {
        for name in ["README.md", "readme.md", "index.md", "INDEX.MD", "Inbox index.md", "Main Notes INDEX.md"] {
            assert!(is_list_note(name), "{name}");
        }
        for name in ["Reindex.md", "index draft.md", "Book index draft.md", "Inbox index.txt", " index.md", "notes.md"] {
            assert!(!is_list_note(name), "{name}");
        }
        assert!(is_list_stem("Nucleus index") && is_list_stem("readme") && !is_list_stem("indexes"));
    }

    #[test]
    fn new_names_use_the_folder_words() {
        assert_eq!(list_note_name("0-Inbox"), "Inbox index.md");
        assert_eq!(list_note_name("1-Main-Notes"), "Main Notes index.md");
        assert_eq!(list_note_name("2-Daily-Notes"), "Daily Notes index.md");
        assert_eq!(list_note_name("Side-Work"), "Side Work index.md");
        assert_eq!(list_note_name("2026-Taxes"), "2026 Taxes index.md");
        assert_eq!(list_note_name("Nucleus"), "Nucleus index.md");
    }

    #[test]
    fn a_folder_never_gets_a_second_list_note() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Side-Work");
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(leaf_for(&dir, "README.md"), "Side Work index.md");
        assert_eq!(leaf_for(&dir, "index.md"), "Side Work index.md");
        assert_eq!(leaf_for(&dir, "Plans index.md"), "Plans index.md");
        assert_eq!(leaf_for(&dir, "notes.md"), "notes.md");
        std::fs::write(dir.join("README.md"), "x").unwrap();
        assert_eq!(leaf_for(&dir, "index.md"), "README.md");
        std::fs::write(dir.join("index.md"), "x").unwrap();
        assert_eq!(leaf_for(&dir, "README.md"), "index.md");
        std::fs::write(dir.join("Plans index.md"), "x").unwrap();
        assert_eq!(leaf_for(&dir, "README.md"), "Plans index.md");
        std::fs::write(dir.join("Side Work index.md"), "x").unwrap();
        assert_eq!(leaf_for(&dir, "Other index.md"), "Side Work index.md");
        assert_eq!(leaf_for(&dir, "notes.md"), "notes.md");
    }
}
