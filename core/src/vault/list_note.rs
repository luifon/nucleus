//! A folder's list note: the note that lists or explains the other notes of
//! its folder.
//!
//! The vault's naming rule of 2026-12-10: a list note is named after its
//! folder and ends in `index` (`Archives index.md`, `Nucleus index.md`,
//! `Wellbeing check-ins index.md`), because many notes named `README.md` or
//! `index.md` cannot be told apart in Obsidian. Older list notes keep the
//! names `README.md` and `index.md` until they are renamed.
//!
//! A note is the list note OF A FOLDER when its name is `README.md` or
//! `index.md` (any letter case), or when the last word of its name is
//! `index` and every word of the folder's name occurs in the rest of the
//! note's name as a whole word, in any order. A name that only ends in
//! `index` (`Stock index.md` in the folder `_needs-me`) is an ordinary note.
//!
//! Words are compared after: lower case, accents removed (NFD, combining
//! marks dropped), and splitting at every character that is not a letter or
//! digit (so hyphens, underscores, spaces and other punctuation separate
//! words). A leading PARA number of a top folder (`0-` to `9-`) is not a
//! word of the folder (`7-Archives` is `archives`).
//!
//! The tests run the table `core/testdata/list_note_vectors.json`.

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

/// The folder name without a leading PARA number (`7-Archives` → `Archives`).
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
    fn the_table_of_list_note_names() {
        let v = vectors();
        for case in v["is_list_note_of"].as_array().unwrap() {
            let (folder, file) = (s(&case["folder"]), s(&case["file"]));
            assert_eq!(is_list_note_of(folder, file), case["expected"].as_bool().unwrap(), "{folder:?} {file:?}");
        }
    }
}
