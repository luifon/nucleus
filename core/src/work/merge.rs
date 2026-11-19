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

/// Whether a Rust file defines or names a Nucleus-style migration (ruling
/// Q7, review P10-03), by a rule that reads the whole file across lines:
/// the type by the path it is written with (`migrate::Migration`, or
/// `Migration` inside a `migrate::{…}` import), or a struct value
/// `Migration {` with any whitespace or line breaks before the brace.
pub fn defines_migration(text: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?s)migrate\s*::\s*Migration\b|migrate\s*::\s*\{[^}]*\bMigration\b|\bMigration\s*\{").unwrap()).is_match(text)
}

/// Why a run must be published as `branch`, decided by code from the
/// changed paths of `base..integration` (`--name-only -z`, ruling Q7): a
/// path that matches `install_paths` or `migration_paths`, or a changed
/// `.rs` file that, in its version at the base or at the integration
/// commit, defines a migration ([`defines_migration`]). A file that cannot
/// be read for this check forces branch. `None` when nothing forces it.
pub async fn forced_branch(
    mirror: &Path,
    base: &str,
    integration: &str,
    install_paths: &[String],
    migration_paths: &[String],
) -> Result<Option<String>> {
    let files = super::git::changed_files(mirror, base, integration).await?;
    for f in &files {
        if let Some(p) = install_paths.iter().find(|p| glob_match(p, f)) {
            return Ok(Some(format!("the change touches {f}, which matches install_paths {p:?}")));
        }
        if let Some(p) = migration_paths.iter().find(|p| glob_match(p, f)) {
            return Ok(Some(format!("the change touches {f}, which matches migration_paths {p:?}")));
        }
    }
    for f in files.iter().filter(|f| f.ends_with(".rs")) {
        for side in [base, integration] {
            match super::git::file_at(mirror, side, f).await {
                Ok(None) => {}
                Ok(Some(bytes)) => {
                    if defines_migration(&String::from_utf8_lossy(&bytes)) {
                        return Ok(Some(format!("the change touches {f}, which defines a database migration")));
                    }
                }
                Err(e) => return Ok(Some(format!("{f} could not be read for the migration check ({e:#})"))),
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

    /// Review P10-04: every repository file this repository's installers
    /// source or read is covered by the example's `install_paths`. The
    /// install scripts are walked with the files they source and every
    /// repository file they name, in each form the installers use for the
    /// repository root (`$WORKSPACE_ROOT/`, `$repo/`) and for their own
    /// folder (`$SCRIPT_DIR/`, `$here/`, review S-15), with `..` resolved;
    /// a path that is not in the repository (`.env`, generated files, the
    /// built `target/release/delete-guard`) is runtime state. The crate a
    /// hook binary is built from (`tools/hooks/delete-guard`) is under
    /// `tools/` and so an installation input too.
    #[test]
    fn the_installation_inputs_of_this_repository_are_listed() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let example = std::fs::read_to_string(repo.join("nucleus.toml.example")).unwrap();
        let line = example.lines().find(|l| l.contains("install_paths = [")).unwrap();
        let globs: Vec<String> =
            line[line.find('[').unwrap() + 1..line.find(']').unwrap()].split(',').map(|g| g.trim().trim_matches('"').to_string()).filter(|g| !g.is_empty()).collect();
        let mut todo: Vec<String> = Vec::new();
        let mut stack = vec![repo.join("tools")];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.file_name().unwrap().to_string_lossy().starts_with("install") && p.extension().is_some_and(|x| x == "sh") {
                    todo.push(p.strip_prefix(repo).unwrap().to_string_lossy().into_owned());
                }
            }
        }
        assert!(todo.len() >= 5, "{todo:?}");
        let re = regex::Regex::new(r#"\$\{?(WORKSPACE_ROOT|SCRIPT_DIR|repo|here)\}?/([A-Za-z0-9_./{}$-]+)"#).unwrap();
        let mut seen: Vec<String> = Vec::new();
        while let Some(rel) = todo.pop() {
            if seen.contains(&rel) {
                continue;
            }
            seen.push(rel.clone());
            let text = std::fs::read_to_string(repo.join(&rel)).unwrap_or_default();
            let dir = Path::new(&rel).parent().unwrap().to_string_lossy().into_owned();
            for c in re.captures_iter(&text) {
                let tail = c[2].trim_end_matches(['"', '.']);
                if tail.contains('$') || tail.contains('{') {
                    continue;
                }
                let joined = if matches!(&c[1], "SCRIPT_DIR" | "here") { format!("{dir}/{tail}") } else { tail.to_string() };
                // Resolve `..` parts (`$here/../lib/settings-lock.sh`).
                let mut parts: Vec<&str> = Vec::new();
                for part in joined.split('/') {
                    match part {
                        "." | "" => {}
                        ".." => {
                            parts.pop();
                        }
                        p => parts.push(p),
                    }
                }
                let path = parts.join("/");
                if !repo.join(&path).is_file() {
                    continue;
                }
                assert!(globs.iter().any(|g| glob_match(g, &path)), "{rel} uses {path}, which install_paths {globs:?} does not cover");
                if path.ends_with(".sh") {
                    todo.push(path);
                }
            }
        }
        assert!(seen.iter().any(|s| s == "tools/deploy/instance-names.sh"), "{seen:?}");
        assert!(seen.iter().any(|s| s == "tools/lib/settings-lock.sh"), "a `$repo/` or `$here/../` reference is walked: {seen:?}");
        assert!(globs.iter().any(|g| glob_match(g, "tools/hooks/delete-guard/src/main.rs")), "the hook binary's crate is an installation input");
    }

    #[test]
    fn migration_definitions_across_lines() {
        assert!(defines_migration("    crate::migrate::Migration { version: 23, name: \"x\", step: S },"));
        // Review P10-03: a definition written over several lines.
        assert!(defines_migration("use crate::migrate::Migration;\nconst M: &[Migration] = &[\n    Migration {\n        version: 9,\n        name: \"x\",\n        step: S,\n    },\n];\n"));
        assert!(defines_migration("const M: &[X] = &[\n    Migration\n    {\n        version: 9,\n    },\n];"));
        assert!(defines_migration("use crate::migrate::{Step, Migration};\ntype M = Migration;"));
        assert!(!defines_migration("// a migration is a value\nlet m = Migrations::new();"));
    }
}
