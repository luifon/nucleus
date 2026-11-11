//! The guard's own files (review finding R2-M2).
//!
//! A command that names one of these files can change what the guard
//! decides: the token store (a forged entry passes a delete), the installed
//! hook binary and wrapper, the per-machine configuration (`allowed = ["/"]`
//! removes the outside-folder check), and the Claude Code settings files
//! that hold the hook entry. The walker refuses any command whose words or
//! output redirections resolve into them, except programs it knows only read
//! files. A program that writes these files without naming them in the
//! command is the write sandbox's case (ADR-041 layer 2).

use crate::fsx;
use std::path::{Path, PathBuf};

/// Default folder of the installed hook (`install-delete-guard.sh --dest`).
pub const HOOK_DIR: &str = ".local/share/nucleus/hooks";

#[derive(Debug, Clone, Default)]
pub struct Guarded {
    /// Folders: the path itself and everything under it.
    dirs: Vec<PathBuf>,
    /// Single files.
    files: Vec<PathBuf>,
}

/// `p` and its canonical form (when the two differ).
fn both(p: PathBuf) -> Vec<PathBuf> {
    let c = fsx::canonical_prefix(&p);
    if c == p {
        vec![p]
    } else {
        vec![p, c]
    }
}

impl Guarded {
    /// The guard's files for this user: the token store folder `state_dir`,
    /// the hook folder (the default one, and the folder of the running binary
    /// when it is the installed `delete-guard`), and the configuration file.
    /// Claude Code settings files are matched by name (`is_settings`).
    pub fn for_user(home: &Path, state_dir: &Path) -> Guarded {
        let mut dirs = Vec::new();
        dirs.extend(both(state_dir.to_path_buf()));
        dirs.extend(both(home.join(HOOK_DIR)));
        if let Ok(exe) = std::env::current_exe() {
            if exe.file_name().is_some_and(|n| n == "delete-guard") {
                if let Some(d) = exe.parent() {
                    dirs.extend(both(d.to_path_buf()));
                }
            }
        }
        let files = both(crate::policy::config_path(home));
        Guarded { dirs, files }
    }

    /// Why `p` is one of the guard's files, or `None`.
    pub fn hit(&self, p: &Path) -> Option<&'static str> {
        if self.dirs.iter().any(|d| p.starts_with(d)) {
            return Some("is in the delete guard's own folders (its token store or its installed hook)");
        }
        if self.files.iter().any(|f| p == f) {
            return Some("is the delete guard's configuration file");
        }
        if is_settings(p) {
            return Some("is a Claude Code settings file, which holds the delete guard's hook entry");
        }
        None
    }

    /// Whether a glob in folder `dir` can match one of the guard's files.
    pub fn hit_dir(&self, dir: &Path) -> Option<&'static str> {
        if self.dirs.iter().any(|d| dir.starts_with(d)) {
            return Some("is in the delete guard's own folders (its token store or its installed hook)");
        }
        if self.files.iter().any(|f| f.parent() == Some(dir)) {
            return Some("can match the delete guard's configuration file");
        }
        if dir.file_name().is_some_and(|n| n == ".claude") {
            return Some("can match a Claude Code settings file, which holds the delete guard's hook entry");
        }
        None
    }
}

/// `…/.claude/settings*.json`: the user's and every project's Claude Code
/// settings files (`settings.json`, `settings.local.json`).
pub fn is_settings(p: &Path) -> bool {
    let parent_is_claude = p
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|n| n == ".claude");
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
    parent_is_claude
        && name.is_some_and(|n| n.starts_with("settings") && n.ends_with(".json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_names() {
        assert!(is_settings(Path::new("/h/.claude/settings.json")));
        assert!(is_settings(Path::new("/r/.claude/settings.local.json")));
        assert!(!is_settings(Path::new("/r/.claude/skills/x.json")));
        assert!(!is_settings(Path::new("/r/claude/settings.json")));
    }
}
