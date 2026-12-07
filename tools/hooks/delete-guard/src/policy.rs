//! Location of the delete guard configuration reserved by the hook.

use std::path::{Path, PathBuf};

pub fn config_path(home: &Path) -> PathBuf {
    match std::env::var_os("NUCLEUS_DELETE_GUARD_CONFIG") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => home.join(".config/nucleus/delete-guard.toml"),
    }
}
