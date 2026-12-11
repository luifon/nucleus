//! A folder's list note: the note that lists or explains the other notes of
//! its folder.
//!
//! The vault's naming rule of 2026-12-10: a list note is named after its
//! folder and ends in `index` (`Inbox index.md`, `Nucleus index.md`,
//! `Wellbeing check-ins index.md`), because many notes named `README.md` or
//! `index.md` cannot be told apart in Obsidian. Older list notes keep the
//! names `README.md` and `index.md` until they are renamed.
//!
//! A note is the list note OF A FOLDER when its name is `README.md` or
//! `index.md` (any letter case), or when the last word of its name is
//! `index` and every word of the folder's name occurs in the rest of the
//! note's name as a whole word, in any order. A name that only ends in
//! `index` (`Stock index.md` in the folder `Needs-me`) is an ordinary note.
//!
//! Words are compared after: lower case, accents removed (NFD, combining
//! marks dropped), and splitting at every character that is not a letter or
//! digit (so hyphens, underscores, spaces and other punctuation separate
//! words). A leading PARA number of a top folder (`0-` to `9-`) is not a
//! word of the folder (`0-Inbox` is `inbox`).
//!
//! The WhatsApp brain dump has the same rules in
//! `messaging/whatsapp/src/vault_list_note.ts`; both run the test table
//! `core/testdata/list_note_vectors.json`. Change both together.

use std::path::Path;
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// The words of `text`: lower case, accents removed, split at every
/// character that is not a letter or digit.
pub fn words(text: &str) -> Vec<String> {
    let folded: String = text.to_lowercase().nfd().filter(|c| !is_combining_mark(*c)).collect();
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The folder name without a leading PARA number (`0-Inbox` → `Inbox`).
fn without_para_number(folder_name: &str) -> &str {
    let b = folder_name.as_bytes();
    if b.len() > 2 && b[0].is_ascii_digit() && b[1] == b'-' {
        &folder_name[2..]
    } else {
        folder_name
    }
}

/// The words of a folder name, without a leading PARA number.
pub fn folder_words(folder_name: &str) -> Vec<String> {
    words(without_para_number(folder_name))
}

/// The stem of a markdown file name (`.md` in any letter case), or `None`.
fn md_stem(file_name: &str) -> Option<&str> {
    let n = file_name.len();
    (n >= 3 && file_name.is_char_boundary(n - 3) && file_name[n - 3..].eq_ignore_ascii_case(".md"))
        .then(|| &file_name[..n - 3])
}

/// True for the two old names, `README.md` and `index.md` (any letter case).
pub fn is_old_name(file_name: &str) -> bool {
    md_stem(file_name).is_some_and(|stem| stem.eq_ignore_ascii_case("readme") || stem.eq_ignore_ascii_case("index"))
}

/// True when `file_name` is the list note of the folder named `folder_name`
/// (the rule in the module documentation).
pub fn is_list_note_of(folder_name: &str, file_name: &str) -> bool {
    let Some(stem) = md_stem(file_name) else { return false };
    if is_old_name(file_name) {
        return true;
    }
    let mut note = words(stem);
    if note.pop().as_deref() != Some("index") {
        return false;
    }
    let folder = folder_words(folder_name);
    !folder.is_empty() && folder.iter().all(|w| note.contains(w))
}

/// The name of a new list note of the folder `folder_name`: the folder name
/// without a leading PARA number, hyphens as spaces, then ` index.md`
/// (`Side-Work` → `Side Work index.md`).
pub fn list_note_name(folder_name: &str) -> String {
    let words = without_para_number(folder_name).replace('-', " ");
    let words = words.trim();
    if words.is_empty() {
        "index.md".to_string()
    } else {
        format!("{words} index.md")
    }
}

/// The name of the folder `dir` (its last component).
fn dir_name(dir: &Path) -> &str {
    dir.file_name().and_then(|n| n.to_str()).unwrap_or("")
}

/// The list notes directly in `dir`, by name, without `except`.
pub fn list_notes_in(dir: &Path, except: Option<&str>) -> Vec<String> {
    let folder = dir_name(dir);
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut found: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| Some(name.as_str()) != except && is_list_note_of(folder, name))
        .collect();
    found.sort();
    found
}

/// The file name a writer uses when it is asked to write `leaf` into the
/// folder `dir`. `moving` names a file of `dir` that is being renamed to
/// `leaf`; it does not count as an existing file of the folder.
///
/// - A file of the folder with this exact name receives the text (the
///   writer named it).
/// - Any other name that is not a list-note name of this folder is used as
///   it is.
/// - A list-note name: the folder's one list note under any of its names,
///   so a folder never gets a second one (a list note named in another
///   letter case counts as named). None: `<folder words> index.md` for
///   `README.md` / `index.md`, the name itself otherwise. More than one:
///   `Err` with the reason; nothing may be written.
pub fn leaf_for(dir: &Path, leaf: &str, moving: Option<&str>) -> Result<String, String> {
    if Some(leaf) != moving && dir.join(leaf).is_file() && listed(dir, leaf) {
        return Ok(leaf.to_string());
    }
    let folder = dir_name(dir);
    if !is_list_note_of(folder, leaf) {
        return Ok(leaf.to_string());
    }
    let found = list_notes_in(dir, moving);
    if let Some(same) = found.iter().find(|n| n.to_lowercase() == leaf.to_lowercase()) {
        return Ok(same.clone());
    }
    match found.as_slice() {
        [] if is_old_name(leaf) => Ok(list_note_name(folder)),
        [] => Ok(leaf.to_string()),
        [one] => Ok(one.clone()),
        many => Err(format!(
            "the folder {folder} has more than one list note ({}); nothing was written. Keep one of them",
            many.join(", ")
        )),
    }
}

/// True when the folder listing holds `leaf` with exactly this name (a
/// case-insensitive file system also answers `is_file` for another case).
fn listed(dir: &Path, leaf: &str) -> bool {
    std::fs::read_dir(dir)
        .map(|entries| entries.flatten().any(|e| e.file_name().to_str() == Some(leaf)))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn vectors() -> Value {
        serde_json::from_str(include_str!("../../testdata/list_note_vectors.json")).unwrap()
    }

    fn s(v: &Value) -> &str {
        v.as_str().unwrap()
    }

    #[test]
    fn the_shared_table_of_list_note_names() {
        let v = vectors();
        for case in v["is_list_note_of"].as_array().unwrap() {
            let (folder, file) = (s(&case["folder"]), s(&case["file"]));
            assert_eq!(is_list_note_of(folder, file), case["expected"].as_bool().unwrap(), "{folder:?} {file:?}");
        }
        for case in v["list_note_name"].as_array().unwrap() {
            let folder = s(&case["folder"]);
            let name = list_note_name(folder);
            assert_eq!(name, s(&case["expected"]), "{folder:?}");
            assert!(is_list_note_of(folder, &name), "a new name is a list note of its folder: {name:?}");
        }
    }

    #[test]
    fn the_shared_table_of_writer_targets() {
        for case in vectors()["leaf_for"].as_array().unwrap() {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join(s(&case["folder"]));
            std::fs::create_dir(&dir).unwrap();
            for file in case["files"].as_array().unwrap() {
                std::fs::write(dir.join(s(file)), "x").unwrap();
            }
            let got = leaf_for(&dir, s(&case["leaf"]), case["moving"].as_str());
            if case["refused"].as_bool() == Some(true) {
                assert!(got.as_ref().is_err_and(|e| e.contains("more than one list note")), "{case}: {got:?}");
            } else {
                assert_eq!(got.as_deref(), Ok(s(&case["expected"])), "{case}");
            }
        }
    }
}
