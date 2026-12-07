//! Where the operator-private skills live (ADR-008, ADR-032).
//!
//! Two skill trees under the workspace root:
//!   - `<workspace>/.nucleus/.claude/skills/<name>/SKILL.md` — operator-personal
//!     (`.nucleus/` is gitignored and is its own local git repository)
//!   - `<workspace>/.claude/skills/<name>/SKILL.md` — committed
//!
//! Claude Code loads `.claude/skills/` from every `--add-dir` directory, so
//! every Nucleus-spawned session gets `--add-dir <workspace>/.nucleus`
//! (see `claude_session::build_claude_args`).

use std::path::{Path, PathBuf};

/// Gitignored operator-private directory under the workspace root. Passed to
/// every Nucleus-spawned session as `--add-dir`, so its `.claude/skills/`
/// tree loads alongside the repo's.
pub const PRIVATE_DIR: &str = ".nucleus";

/// `<workspace_root>/.nucleus` — the operator-private directory.
pub fn private_dir(workspace_root: &Path) -> PathBuf {
    workspace_root.join(PRIVATE_DIR)
}
