//! Refusals for state that an older deployment left behind (ADR-049 S8,
//! ADR-048 withdrawn).
//!
//! The old machine role variable in `.env` or in the environment, or the files
//! `memory/move-fence.json` and `memory/control-plane-elsewhere.json`, mean
//! that a removed deployment mode may still own this workspace. The binary
//! refuses to start a command ([`check`]) and to open a database of the
//! workspace ([`refuse_for_db`]) while one of them is present. The files are
//! refused by their presence alone: they are never read, interpreted or
//! removed.
//!
//! These checks were part of the restore gate of the update generations
//! (ADR-043); the gate was removed in the sixth round of ADR-052 and the
//! checks stayed.

use anyhow::Result;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct LegacyMoveState {
    pub file: PathBuf,
    pub check_error: Option<String>,
}

impl std::fmt::Display for LegacyMoveState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LegacyMoveState: {}; check the old deployment and remove this file before starting Nucleus", self.file.display())?;
        if let Some(error) = &self.check_error {
            write!(f, " (cannot check: {error})")?;
        }
        Ok(())
    }
}

impl std::error::Error for LegacyMoveState {}

/// Refuse when the old machine role variable is set in this process's
/// environment or written in `<root>/.env`.
pub fn refuse_legacy_machine_role(root: Option<&Path>) -> Result<()> {
    const OLD_ROLE: &str = "NUCLEUS_MACHINE_ROLE";
    let in_file = root
        .and_then(|root| dotenvy::from_path_iter(root.join(".env")).ok())
        .is_some_and(|mut entries| entries.any(|entry| entry.is_ok_and(|(key, _)| key == OLD_ROLE)));
    if std::env::var_os(OLD_ROLE).is_some() || in_file {
        anyhow::bail!("LegacyMachineRole: NUCLEUS_MACHINE_ROLE is no longer used; remove it from .env and the process environment after checking the actual writer")
    }
    Ok(())
}

/// Refuse when `root` still has the old machine role or a file of the old
/// manual move. Presence alone refuses, including a broken symbolic link.
pub fn refuse_legacy_move(root: &Path) -> Result<()> {
    refuse_legacy_machine_role(Some(root))?;
    for name in ["memory/move-fence.json", "memory/control-plane-elsewhere.json"] {
        let file = root.join(name);
        match std::fs::symlink_metadata(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            result => {
                return Err(LegacyMoveState { file, check_error: result.err().map(|e| e.to_string()) }.into());
            }
        }
    }
    Ok(())
}

/// The workspace roots this process belongs to: the checkout whose
/// `target/release/` holds the running binary, and `NUCLEUS_WORKSPACE_ROOT`.
pub fn roots_of_this_process() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
        if let Some(root) = exe.parent().filter(|p| p.ends_with("target/release")).and_then(|p| p.parent()).and_then(|p| p.parent()) {
            out.push(root.to_path_buf());
        }
    }
    if let Ok(r) = std::env::var("NUCLEUS_WORKSPACE_ROOT") {
        let r = PathBuf::from(r);
        if !out.contains(&r) {
            out.push(r);
        }
    }
    out
}

/// The check at the start of the binary: the old machine role in the
/// environment, and the old state in each of `roots`.
pub fn check(roots: &[PathBuf]) -> Result<()> {
    refuse_legacy_machine_role(None)?;
    for root in roots {
        refuse_legacy_move(root)?;
    }
    Ok(())
}

/// The workspace root of a database at `<root>/memory/<file>`; None for a
/// database elsewhere (tests, in-memory databases).
pub fn root_of_db(db: &Path) -> Option<PathBuf> {
    let dir = db.parent()?;
    if dir.file_name()? != "memory" {
        return None;
    }
    Some(dir.parent().map(Path::to_path_buf).unwrap_or_default())
}

/// [`refuse_legacy_move`] for the workspace of the database at `db`; a
/// database outside a `memory/` directory is not checked.
pub fn refuse_for_db(db: &Path) -> Result<()> {
    match root_of_db(db) {
        Some(root) => refuse_legacy_move(&root),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obsolete_deployment_files_refuse_start_without_interpreting_or_removing_them() {
        for name in ["memory/move-fence.json", "memory/control-plane-elsewhere.json"] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path();
            std::fs::create_dir(root.join("memory")).unwrap();
            let file = root.join(name);
            std::fs::write(&file, "secret-invalid-json").unwrap();
            let error = check(&[root.to_path_buf()]).unwrap_err();
            assert!(error.downcast_ref::<LegacyMoveState>().is_some());
            assert!(error.to_string().contains(&file.display().to_string()));
            assert!(!error.to_string().contains("secret-invalid-json"));
            assert!(refuse_for_db(&root.join("memory/tasks.db")).is_err());
            assert!(file.exists());
            std::fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink(root.join("absent"), &file).unwrap();
            assert!(check(&[root.to_path_buf()]).is_err());
            std::fs::remove_file(&file).unwrap();
            check(&[root.to_path_buf()]).unwrap();
            refuse_for_db(&root.join("memory/tasks.db")).unwrap();
        }
    }

    #[test]
    fn f6_f8_start_refuses_both_obsolete_workspace_roles_and_accepts_unset() {
        let d = tempfile::tempdir().unwrap();
        for value in ["control", "node", ""] {
            std::fs::write(d.path().join(".env"), format!("NUCLEUS_MACHINE_ROLE={value}\n")).unwrap();
            let error = check(&[d.path().to_path_buf()]).unwrap_err().to_string();
            assert!(error.contains("LegacyMachineRole") && error.contains("no longer used") && error.contains("remove"), "{error}");
        }
        std::fs::write(d.path().join(".env"), "").unwrap();
        check(&[d.path().to_path_buf()]).unwrap();
    }

    #[test]
    fn a_database_outside_memory_has_no_root() {
        assert_eq!(root_of_db(Path::new("/w/memory/tasks.db")), Some(PathBuf::from("/w")));
        assert_eq!(root_of_db(Path::new("/w/other/tasks.db")), None);
    }
}
