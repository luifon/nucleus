//! The only folders whose Claude Code folder trust screen a session start
//! may confirm (first real run on the test instance, 2026-11-22).
//!
//! Claude Code asks "Is this a project you created or one you trust?" the
//! first time it starts in a folder. Nucleus confirms that question only for
//! a folder Nucleus itself created to run its own sessions in:
//!
//! - an engineer profile's private question folder,
//!   `<workspace>/memory/runner-private/agent-workdirs/<name>`
//!   ([`question_root`]): inside the runner-private folder, which every
//!   session profile's write sandbox denies, owned by this user, writable
//!   by no one else, and empty at every start (review of the first real
//!   run, H1: the earlier `memory/agent-workdirs/` was writable by every
//!   agentic session, which could plant project settings there).
//!
//! The content of a clone comes from the repository and its builders, so
//! trusting the folder must not load what it holds: every session outside
//! the workspace starts with `--setting-sources user --strict-mcp-config`
//! (`claude_session::outside_workspace`).
//!
//! Never the workspace root, a vault, a repository checkout or any other
//! folder: there the start fails with
//! [`super::StartError::FolderTrustNotAllowed`] and the operator answers the
//! screen once by hand. Nucleus never writes Claude Code's configuration
//! files to pre-approve a folder.
//!
//! Enforcement: a [`TrustableFolder`] can only be made by [`TrustableFolder::of`]
//! (its field is private), the task worker sets it on its session
//! (`tasks::worker_profile_as`), and the start answers the screen only when
//! the session's working directory is that folder
//! (`claude_session::may_answer_trust`), checked again on the folder as it
//! is at the start.

use std::path::{Path, PathBuf};


/// A folder Nucleus created for its sessions (see the module text). The
/// path is canonical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustableFolder(PathBuf);

impl TrustableFolder {
    /// A folder for the session-start tests, without the rules.
    #[cfg(test)]
    pub(crate) fn for_test(path: &Path) -> Self {
        Self(path.canonicalize().unwrap())
    }

    /// True when `cwd`, as it is now, is this folder.
    pub fn is(&self, cwd: &Path) -> bool {
        std::fs::symlink_metadata(cwd).is_ok_and(|m| m.is_dir()) && cwd.canonicalize().is_ok_and(|c| c == self.0)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}
