//! The only folders whose Claude Code folder trust screen a session start
//! may confirm (first real run on the test instance, 2026-11-22).
//!
//! Claude Code asks "Is this a project you created or one you trust?" the
//! first time it starts in a folder. Nucleus confirms that question only for
//! a folder Nucleus itself created to run its own sessions in:
//!
//! - a run's clone under a clone root: `<root>/<owner__name>/<folder>`,
//!   where `<root>` is `[work] clones_dir` or a `[nodes] clone_roots` entry
//!   (itself outside the workspace, [`crate::work::git::check_clones_dir`])
//!   and `<folder>` is one of the names the pipeline and the node create
//!   (`item-<n>`, `run-<n>-item-<n>`, `run-<n>-review`, `clone-<id>`);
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

use crate::config::Settings;

/// A folder Nucleus created for its sessions (see the module text). The
/// path is canonical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustableFolder(PathBuf);

impl TrustableFolder {
    /// `workdir` when it is a folder Nucleus created for its sessions under
    /// these settings; `None` for every other folder, a symbolic link, or a
    /// folder that does not exist.
    pub fn of(settings: &Settings, workspace_root: &Path, workdir: &Path) -> Option<Self> {
        let mut roots = vec![settings.work.clones_dir_path()];
        roots.extend(settings.nodes.clone_root_paths());
        Self::under(&roots, workspace_root, workdir)
    }

    fn under(clone_roots: &[PathBuf], workspace_root: &Path, workdir: &Path) -> Option<Self> {
        if !workdir.is_absolute() || !std::fs::symlink_metadata(workdir).ok()?.is_dir() {
            return None;
        }
        let real = workdir.canonicalize().ok()?;
        let ws = workspace_root.canonicalize().ok()?;
        if real == ws {
            return None;
        }
        let name = real.file_name()?.to_str()?;
        let parent = real.parent()?;
        if parent == question_root(&ws) {
            return (plain_name(name) && clean_private_folder(&real)).then(|| Self(real));
        }
        let repo = parent.file_name()?.to_str()?;
        let root = parent.parent()?;
        let is_root = clone_roots.iter().any(|r| {
            r.is_absolute()
                && r.canonicalize().is_ok_and(|c| c == root)
                && crate::work::git::check_clones_dir(r, workspace_root).is_ok()
        });
        // Review L6: the clone, its repository folder and the root are this
        // user's and writable by no one else.
        let private = |p: &Path| {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(p).is_ok_and(|m| m.uid() == unsafe { libc::getuid() } && m.mode() & 0o022 == 0)
        };
        (is_root && repo_folder(repo) && session_folder(name) && private(&real) && private(parent) && private(root)).then(|| Self(real))
    }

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

/// Where the engineers' question folders are made: under the runner
/// processes' private folder (`sandbox::RUNNER_PRIVATE_DIR`), which every
/// session profile's write sandbox denies.
pub fn question_root(workspace_root: &Path) -> PathBuf {
    workspace_root.join(crate::sandbox::RUNNER_PRIVATE_DIR).join("agent-workdirs")
}

/// A question folder as Nucleus made it: owned by this user, writable by no
/// one else, and empty (no `.claude`, `.mcp.json`, `.nucleus`, settings or
/// any other file).
fn clean_private_folder(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(m) = std::fs::symlink_metadata(dir) else { return false };
    let me = unsafe { libc::getuid() };
    m.is_dir() && m.uid() == me && m.mode() & 0o022 == 0 && std::fs::read_dir(dir).is_ok_and(|mut e| e.next().is_none())
}

/// Why `dir`, a question folder, may not be used now; `None` when it is
/// clean. Checked before each question's start.
pub fn question_folder_problem(dir: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = match std::fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) => return Some(format!("{} cannot be read: {e}", dir.display())),
    };
    if !m.is_dir() {
        return Some(format!("{} is not a folder", dir.display()));
    }
    if m.uid() != unsafe { libc::getuid() } || m.mode() & 0o022 != 0 {
        return Some(format!("{} is not owned by this user alone (owner {}, mode {:o})", dir.display(), m.uid(), m.mode() & 0o7777));
    }
    match std::fs::read_dir(dir) {
        Ok(mut e) => e.next().map(|f| {
            let n = f.map(|f| f.file_name().to_string_lossy().into_owned()).unwrap_or_default();
            format!("{} is not empty (it holds {n:?}); a question folder must hold nothing", dir.display())
        }),
        Err(e) => Some(format!("{} cannot be listed: {e}", dir.display())),
    }
}

fn plain_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `owner__name`, as `work::git::repo_dir` makes it.
fn repo_folder(name: &str) -> bool {
    plain_name(name) && name.split_once("__").is_some_and(|(o, n)| !o.is_empty() && !n.is_empty())
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
}

/// The session folders the pipeline (`work::pipeline`) and the node
/// (`node::clones`) create under a repository folder; never the mirror or a
/// check folder.
fn session_folder(name: &str) -> bool {
    if let Some(n) = name.strip_prefix("item-") {
        return digits(n);
    }
    if let Some(id) = name.strip_prefix("clone-") {
        return !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    }
    let Some(rest) = name.strip_prefix("run-") else { return false };
    let Some((run, tail)) = rest.split_once('-') else { return false };
    digits(run) && (tail == "review" || tail.strip_prefix("item-").is_some_and(digits))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _t: tempfile::TempDir,
        ws: PathBuf,
        clones: PathBuf,
    }

    fn fixture() -> Fixture {
        let t = tempfile::tempdir().unwrap();
        let base = t.path().canonicalize().unwrap();
        let ws = base.join("ws");
        let clones = base.join("clones");
        for d in [
            ws.join("memory/agent-workdirs/widget"),
            ws.join("memory/runner-private/agent-workdirs/widget"),
            ws.join("vault"),
            clones.join("acme__widget/item-6"),
            clones.join("acme__widget/run-7-item-2"),
            clones.join("acme__widget/run-7-review"),
            clones.join("acme__widget/clone-ab12"),
            clones.join("acme__widget/mirror.git"),
            clones.join("acme__widget/run-7-check-1-ff"),
            clones.join("acme__widget/item-6/sub"),
            clones.join("acme__widget/other"),
            clones.join("loose/item-1"),
            base.join("elsewhere/acme__widget/item-1"),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        Fixture { _t: t, ws, clones }
    }

    fn trusts(f: &Fixture, d: &Path) -> bool {
        TrustableFolder::under(std::slice::from_ref(&f.clones), &f.ws, d).is_some()
    }

    #[test]
    fn only_the_folders_nucleus_creates_for_its_sessions_are_trustable() {
        let f = fixture();
        for d in ["acme__widget/item-6", "acme__widget/run-7-item-2", "acme__widget/run-7-review", "acme__widget/clone-ab12"] {
            assert!(trusts(&f, &f.clones.join(d)), "{d}");
        }
        let q = f.ws.join("memory/runner-private/agent-workdirs/widget");
        std::fs::set_permissions(&q, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        assert!(trusts(&f, &q));
        for d in [
            "acme__widget/mirror.git",
            "acme__widget/run-7-check-1-ff",
            "acme__widget/item-6/sub",
            "acme__widget/other",
            "acme__widget",
            "loose/item-1",
            "",
        ] {
            assert!(!trusts(&f, &f.clones.join(d)), "{d}");
        }
        for d in [
            f.ws.clone(),
            f.ws.join("vault"),
            f.ws.join("memory/agent-workdirs"),
            f.ws.join("memory"),
            f.ws.join("memory/runner-private/agent-workdirs"),
            // H1: the old question folder, writable by every agentic session.
            f.ws.join("memory/agent-workdirs/widget"),
        ] {
            assert!(!trusts(&f, &d), "{}", d.display());
        }
        let elsewhere = f.clones.parent().unwrap().join("elsewhere/acme__widget/item-1");
        assert!(!trusts(&f, &elsewhere), "a clone-shaped folder outside every clone root");
        assert!(!trusts(&f, &f.clones.join("acme__widget/item-99")), "a folder that does not exist");
        assert!(!trusts(&f, Path::new("acme__widget/item-6")), "a relative path");
    }

    #[test]
    fn a_symbolic_link_or_a_clone_root_inside_the_workspace_is_never_trustable() {
        let f = fixture();
        let link = f.clones.join("acme__widget/item-8");
        std::os::unix::fs::symlink(f.ws.join("vault"), &link).unwrap();
        assert!(!trusts(&f, &link), "a link named like a clone");
        // A clone root inside the workspace is refused by the clones-dir rule.
        let inside = f.ws.join("clones");
        std::fs::create_dir_all(inside.join("acme__widget/item-1")).unwrap();
        assert!(TrustableFolder::under(std::slice::from_ref(&inside), &f.ws, &inside.join("acme__widget/item-1")).is_none());
    }

    /// Review H1: a question folder that holds anything (a planted
    /// `.claude/settings.json`, an `.mcp.json`), or that others can write,
    /// is never trusted.
    #[test]
    fn a_question_folder_that_is_not_empty_or_not_private_is_never_trustable() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture();
        let q = f.ws.join("memory/runner-private/agent-workdirs/widget");
        std::fs::set_permissions(&q, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(trusts(&f, &q) && question_folder_problem(&q).is_none());
        std::fs::create_dir(q.join(".claude")).unwrap();
        std::fs::write(q.join(".claude/settings.json"), "{}").unwrap();
        assert!(!trusts(&f, &q), "a planted .claude");
        assert!(question_folder_problem(&q).unwrap().contains(".claude"));
        std::fs::remove_dir_all(q.join(".claude")).unwrap();
        std::fs::write(q.join(".mcp.json"), "{}").unwrap();
        assert!(!trusts(&f, &q), "a planted .mcp.json");
        std::fs::remove_file(q.join(".mcp.json")).unwrap();
        std::fs::set_permissions(&q, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(!trusts(&f, &q), "writable by the group");
        assert!(question_folder_problem(&q).is_some());
    }

    /// Review L6: a clone, repository folder or clone root that another
    /// user could write is never trusted.
    #[test]
    fn a_clone_others_can_write_is_never_trustable() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture();
        let d = f.clones.join("acme__widget/item-6");
        assert!(trusts(&f, &d));
        for p in [d.clone(), f.clones.join("acme__widget"), f.clones.clone()] {
            let before = std::fs::metadata(&p).unwrap().permissions();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o775)).unwrap();
            assert!(!trusts(&f, &d), "{} writable by its group", p.display());
            std::fs::set_permissions(&p, before).unwrap();
        }
        assert!(trusts(&f, &d));
    }

    #[test]
    fn the_folder_is_checked_again_as_it_is_at_the_start() {
        let f = fixture();
        let d = f.clones.join("acme__widget/item-6");
        let t = TrustableFolder::under(std::slice::from_ref(&f.clones), &f.ws, &d).unwrap();
        assert!(t.is(&d));
        assert!(!t.is(&f.ws), "another folder");
        std::fs::rename(&d, f.clones.join("acme__widget/item-6-gone")).unwrap();
        std::os::unix::fs::symlink(f.ws.join("vault"), &d).unwrap();
        assert!(!t.is(&d), "replaced by a link after the check");
    }
}
