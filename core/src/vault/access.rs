//! What a display surface (Home) may open (ADR-035).
//!
//! The exclusion rules that keep credential notes out of the search index
//! apply to opening a note by path as well. A caller passes the rules it
//! just loaded ([`Exclusions::load`]), so a rule added to nucleus.toml
//! applies at the next request.
//! nucleus.toml applies at the next request.
//!
//! Paths from a caller are vault-relative. An absolute path, `..`, `.` or
//! an empty component is refused before the filesystem is touched, and the
//! exclusion rules are checked on the path. The note is then opened
//! relative to the vault root descriptor, one component at a time with
//! `O_NOFOLLOW` ([`super::fsx`]): a symlink anywhere below the root is
//! refused (answered as a missing note, the same as the walk, which never
//! follows one), so the path that was checked is the file that is read.
//! The opened descriptor is checked with `fstat` to be a regular file and
//! read directly; the path is never opened a second time. The text is
//! checked by the credential detector before it is returned. No function
//! here returns an absolute path.

use super::exclude::Exclusions;
use super::fsx::{self, Root};
use super::{read_capped, MAX_NOTE_BYTES};
use std::path::{Component, Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

#[derive(Debug)]
pub enum AccessError {
    /// Not a plain vault-relative path (absolute, `..`, `.`, empty).
    Invalid,
    /// Excluded by a path glob or by the credential detector. Callers
    /// answer exactly as for a missing file, so the response does not
    /// confirm that an excluded note exists.
    Excluded,
    NotMarkdown,
    /// Larger than [`MAX_NOTE_BYTES`].
    TooLarge,
    NotFound,
    Io(std::io::Error),
}

impl std::fmt::Display for AccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid => write!(f, "not a vault-relative path"),
            Self::Excluded | Self::NotFound => write!(f, "no such note"),
            Self::NotMarkdown => write!(f, "not a markdown note"),
            Self::TooLarge => write!(f, "note is larger than {MAX_NOTE_BYTES} bytes"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for AccessError {}

fn io(e: std::io::Error) -> AccessError {
    if e.kind() == std::io::ErrorKind::NotFound {
        AccessError::NotFound
    } else {
        AccessError::Io(e)
    }
}

/// Parse a caller-supplied vault-relative path. Only normal components are
/// accepted. Returns the path and its `/`-joined NFC string.
pub fn parse_rel(input: &str) -> Result<(PathBuf, String), AccessError> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.contains('\\') {
        return Err(AccessError::Invalid);
    }
    let path = Path::new(trimmed);
    let mut parts: Vec<String> = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(s) => parts.push(s.to_string_lossy().nfc().collect()),
            _ => return Err(AccessError::Invalid),
        }
    }
    // `a//b` and a trailing `/` normalize away in `components()`; an input
    // with an explicit `.` segment is refused above.
    if parts.is_empty() || trimmed.split('/').any(|s| s == "." || s == "..") {
        return Err(AccessError::Invalid);
    }
    let rel = parts.join("/");
    Ok((PathBuf::from(&rel), rel))
}

/// Map an error from a descriptor-relative open. A refused symlink
/// component answers as a missing note; an entry that is not a regular
/// file as not a note.
fn open_error(e: std::io::Error, not_regular: AccessError) -> AccessError {
    if e.raw_os_error() == Some(libc::EMLINK) {
        AccessError::Excluded
    } else if fsx::is_symlink_refusal(&e) {
        AccessError::NotFound
    } else if e.kind() == std::io::ErrorKind::InvalidInput {
        not_regular
    } else {
        io(e)
    }
}

pub struct OpenedNote {
    /// Vault-relative path (`/`-separated, NFC).
    pub rel: String,
    pub text: String,
}

/// Open a note for display. Path rules first, then a descriptor-relative
/// open that follows no symlink, then the size ceiling, then the
/// credential detector on the text read from the opened descriptor.
pub fn open_note(vault: &Path, ex: &Exclusions, requested: &str) -> Result<OpenedNote, AccessError> {
    let (rel_path, rel) = parse_rel(requested)?;
    if ex.path_excluded(&rel) {
        return Err(AccessError::Excluded);
    }
    if !rel.to_lowercase().ends_with(".md") {
        return Err(AccessError::NotMarkdown);
    }
    let root = Root::open(vault).map_err(io)?;
    let (file, _) = root.open_file(&rel_path).map_err(|e| open_error(e, AccessError::NotMarkdown))?;
    let text = read_capped(file).map_err(io)?.ok_or(AccessError::TooLarge)?;
    if ex.content_excluded(&text) {
        return Err(AccessError::Excluded);
    }
    Ok(OpenedNote { rel, text })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    /// Synthetic vault; names and bodies are invented.
    fn fixture(root: &Path) {
        write(root, "3-Projects/Products/Alpha/index.md", "# Alpha\n\nrocket\n");
        write(root, "4-Areas/Homelab/router.md", "# Router\n");
        write(root, "4-Areas/Accounts/Example.md", "# Example account\n");
        write(root, "6-Pages/keys.md", "api_key: abc\n");
        write(root, "6-Pages/idea.md", "# Idea\n");
        write(root, "secrets/list.md", "# x\n");
        write(root, ".obsidian/app.md", "x");
    }

    fn ex() -> Exclusions {
        Exclusions::new(&[], "").unwrap()
    }

    #[test]
    fn parse_rel_accepts_only_normal_components() {
        assert_eq!(parse_rel("3-Projects/Products/Alpha/index.md").unwrap().1, "3-Projects/Products/Alpha/index.md");
        for bad in ["", "/etc/passwd", "../x.md", "a/../b.md", "./a.md", "a/./b.md", "a\\b.md", "a\0.md"] {
            assert!(matches!(parse_rel(bad), Err(AccessError::Invalid)), "{bad:?}");
        }
    }

    #[test]
    fn open_note_applies_path_and_content_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path().join("vault");
        fixture(&vault);
        write(tmp.path(), "outside.md", "# outside\n");
        let e = ex();

        let n = open_note(&vault, &e, "3-Projects/Products/Alpha/index.md").unwrap();
        assert_eq!(n.rel, "3-Projects/Products/Alpha/index.md");
        assert!(matches!(open_note(&vault, &e, "4-Areas/Homelab/router.md"), Err(AccessError::Excluded)));
        assert!(matches!(open_note(&vault, &e, "4-Areas/Accounts/Example.md"), Err(AccessError::Excluded)));
        assert!(matches!(open_note(&vault, &e, "6-Pages/keys.md"), Err(AccessError::Excluded)));
        assert!(matches!(open_note(&vault, &e, ".obsidian/app.md"), Err(AccessError::Excluded)));
        assert!(matches!(open_note(&vault, &e, "../outside.md"), Err(AccessError::Invalid)));
        let abs = vault.join("3-Projects/Products/Alpha/index.md");
        assert!(matches!(open_note(&vault, &e, abs.to_str().unwrap()), Err(AccessError::Invalid)));
        assert!(matches!(open_note(&vault, &e, "3-Projects/nope.md"), Err(AccessError::NotFound)));

        // A symlink with an innocent name that points at an excluded note,
        // or out of the vault, is not followed: it answers as missing.
        std::os::unix::fs::symlink(vault.join("4-Areas/Homelab/router.md"), vault.join("6-Pages/link.md")).unwrap();
        assert!(matches!(open_note(&vault, &e, "6-Pages/link.md"), Err(AccessError::NotFound)));
        std::os::unix::fs::symlink(tmp.path().join("outside.md"), vault.join("6-Pages/out.md")).unwrap();
        assert!(matches!(open_note(&vault, &e, "6-Pages/out.md"), Err(AccessError::NotFound)));
        // A symlinked folder is not followed either.
        std::os::unix::fs::symlink(tmp.path(), vault.join("6-Pages/up")).unwrap();
        assert!(matches!(open_note(&vault, &e, "6-Pages/up/outside.md"), Err(AccessError::NotFound)));
        // A folder named like a note is not a note.
        fs::create_dir_all(vault.join("6-Pages/dir.md")).unwrap();
        assert!(matches!(open_note(&vault, &e, "6-Pages/dir.md"), Err(AccessError::NotMarkdown)));

        // Size ceiling.
        write(&vault, "5-Resources/big.md", &"x".repeat(MAX_NOTE_BYTES as usize + 1));
        assert!(matches!(open_note(&vault, &e, "5-Resources/big.md"), Err(AccessError::TooLarge)));
    }

    /// Replace `path` atomically (rename over it) with a regular file
    /// holding `text` or with a symlink to `target`.
    fn swap_to_file(path: &Path, text: &str) {
        let tmp = path.with_extension("swap-f");
        fs::write(&tmp, text).unwrap();
        fs::rename(&tmp, path).unwrap();
    }

    fn swap_to_link(path: &Path, target: &Path) {
        let tmp = path.with_extension("swap-l");
        let _ = fs::remove_file(&tmp);
        std::os::unix::fs::symlink(target, &tmp).unwrap();
        fs::rename(&tmp, path).unwrap();
    }

    /// While another thread keeps swapping a note (and, separately, its
    /// folder) between the real entry and a symlink to a file outside the
    /// vault, `open_note` never returns the outside file's text. Before the
    /// descriptor-relative open, the check (canonicalize) and the read
    /// (path open) were separate steps, and a swap between them was
    /// followed.
    #[test]
    fn concurrent_symlink_swap_never_reads_outside() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path().join("vault");
        write(&vault, "6-Pages/n.md", "inside\n");
        write(&vault, "6-Pages/d/m.md", "inside\n");
        write(tmp.path(), "outside/secret.md", "OUTSIDE\n");
        write(tmp.path(), "outside/m.md", "OUTSIDE\n");
        let e = ex();

        // File swap.
        let stop = Arc::new(AtomicBool::new(false));
        let (note, secret, s2) = (vault.join("6-Pages/n.md"), tmp.path().join("outside/secret.md"), stop.clone());
        let t = std::thread::spawn(move || {
            while !s2.load(Ordering::Relaxed) {
                swap_to_link(&note, &secret);
                swap_to_file(&note, "inside\n");
            }
        });
        let mut inside = 0;
        for _ in 0..3000 {
            match open_note(&vault, &e, "6-Pages/n.md") {
                Ok(n) => {
                    assert_eq!(n.text, "inside\n");
                    inside += 1;
                }
                Err(AccessError::NotFound) => {}
                Err(other) => panic!("{other:?}"),
            }
        }
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        assert!(inside > 0, "the real note was never readable");

        // Folder swap: `6-Pages/d` alternates between the real folder
        // and a symlink to the outside folder.
        let real = vault.join("6-Pages/d-real");
        fs::rename(vault.join("6-Pages/d"), &real).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (d, out_dir, real2, s2) = (vault.join("6-Pages/d"), tmp.path().join("outside"), real.clone(), stop.clone());
        let t = std::thread::spawn(move || {
            while !s2.load(Ordering::Relaxed) {
                swap_to_link(&d, &out_dir);
                swap_to_link(&d, &real2);
            }
        });
        for _ in 0..3000 {
            match open_note(&vault, &e, "6-Pages/d/m.md") {
                Ok(n) => panic!("read through a symlinked folder: {:?}", n.text),
                Err(AccessError::NotFound) => {}
                Err(other) => panic!("{other:?}"),
            }
        }
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
    }

}
