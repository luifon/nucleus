//! Result modes (ADR-049 P10): which mode a run is published in, and the
//! rejoin of a run's joined work onto a moved default branch (ruling Q11).
//! Every git command runs in Nucleus's mirror through the guarded start.

use std::path::Path;

use anyhow::{bail, Result};

use super::join;

/// `pattern` matches `path` (`/`-separated): `**` matches any number of
/// whole path parts (also none), `*` any characters within one part, `?`
/// one character within one part.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    fn parts(p: &[&str], s: &[&str]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some(&"**"), _) => parts(&p[1..], s) || (!s.is_empty() && parts(p, &s[1..])),
            (Some(pp), Some(ss)) => part(pp.as_bytes(), ss.as_bytes()) && parts(&p[1..], &s[1..]),
            _ => false,
        }
    }
    fn part(p: &[u8], s: &[u8]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some(b'*'), _) => part(&p[1..], s) || (!s.is_empty() && part(p, &s[1..])),
            (Some(b'?'), Some(_)) => part(&p[1..], &s[1..]),
            (Some(a), Some(b)) => a == b && part(&p[1..], &s[1..]),
            _ => false,
        }
    }
    let p: Vec<&str> = pattern.trim_matches('/').split('/').collect();
    let s: Vec<&str> = path.split('/').collect();
    parts(&p, &s)
}

/// Whether an added line defines a Nucleus-style migration (ruling Q7): a
/// `migrate::Migration` value (`Migration {` in Rust source).
pub fn defines_migration(line: &str) -> bool {
    let l = line.trim_start();
    l.contains("Migration {") && (l.contains("migrate::Migration") || l.contains("version:"))
}

/// Why a run must be published as `branch`, decided by code from the diff
/// `base..integration` (ruling Q7): a changed path that matches one of the
/// repository's `install_paths`, or an added line in a `.rs` file that
/// defines a migration. `None` when nothing forces it.
pub async fn forced_branch(mirror: &Path, base: &str, integration: &str, install_paths: &[String], max_bytes: usize) -> Result<Option<String>> {
    let files = super::git::changed_files(mirror, base, integration).await?;
    for f in &files {
        if let Some(p) = install_paths.iter().find(|p| glob_match(p, f)) {
            return Ok(Some(format!("the change touches {f}, which matches install_paths {p:?}")));
        }
    }
    let Some(diff) = super::git::diff_text(mirror, base, integration, max_bytes).await? else {
        return Ok(Some(format!("the diff is larger than {max_bytes} bytes and could not be checked for migrations")));
    };
    let mut file = String::new();
    for line in diff.lines() {
        if let Some(p) = line.strip_prefix("+++ b/") {
            file = p.to_string();
        } else if line.starts_with("+++ ") {
            file.clear();
        } else if let Some(added) = line.strip_prefix('+') {
            if file.ends_with(".rs") && defines_migration(added) {
                return Ok(Some(format!("the change adds a database migration in {file}")));
            }
        }
    }
    Ok(None)
}

/// The rejoin of a run's joined work onto `new_tip` (ruling Q11): every
/// commit of `old_base..integration` (the join commits, oldest first) is
/// replayed onto the new tip in order, each as one single-parent commit with
/// its own code-owned message and the configured identity, its tree
/// computed by `merge-tree` with the replayed commit's parent as merge base
/// and attributes from the commit it lands on. Returns the new integration
/// commit and, per replayed commit, the old and new ids; a conflict stops
/// the rejoin (`Err` with [`join::JoinRefused`]).
pub async fn rejoin(mirror: &Path, old_base: &str, new_tip: &str, integration: &str, identity: &join::Identity) -> Result<(String, Vec<(String, String)>)> {
    let commits = super::git::rev_list(mirror, old_base, integration).await?;
    if commits.is_empty() {
        bail!("the run has no join commit to rejoin");
    }
    let mut cur = new_tip.to_string();
    let mut map = Vec::new();
    for c in commits {
        let (parents, message, _) = join::commit_facts(mirror, &c).await?;
        let [parent] = parents.as_slice() else { bail!("join commit {c} does not have one parent") };
        match join::merge(mirror, parent, &cur, &c).await? {
            join::Merge::Clean(tree) => {
                let new = join::commit(mirror, &tree, &cur, &message, identity).await?;
                map.push((c, new.clone()));
                cur = new;
            }
            join::Merge::Conflict { files, .. } => {
                let names: Vec<String> = files.iter().map(|f| join::show_path(f)).collect();
                return Err(anyhow::Error::new(join::JoinRefused(format!(
                    "rejoin-conflict: replaying the joined work onto the moved default branch conflicts in {}",
                    names.join(", ")
                ))));
            }
        }
    }
    Ok((cur, map))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob_match("tools/jobs.toml", "tools/jobs.toml"));
        assert!(glob_match("tools/launchd/**", "tools/launchd/a/b.plist"));
        assert!(glob_match("tools/**/install*.sh", "tools/install.sh"));
        assert!(glob_match("tools/**/install*.sh", "tools/deploy/x/install-node.sh"));
        assert!(!glob_match("tools/*.sh", "tools/deploy/a.sh"));
        assert!(!glob_match("tools/jobs.toml", "tools/jobs.toml.example"));
        assert!(glob_match("*.md", "README.md") && !glob_match("*.md", "docs/a.md"));
    }

    #[test]
    fn migration_lines() {
        assert!(defines_migration("    crate::migrate::Migration { version: 23, name: \"x\", step: S },"));
        assert!(defines_migration("Migration { version: 2, name: \"y\", step: s }"));
        assert!(!defines_migration("// a Migration is a value"));
        assert!(!defines_migration("let m = Migration::new();"));
    }
}
