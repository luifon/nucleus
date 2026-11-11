//! Overwrites (ADR-041 §1.2, operator decision 2026-11-11): `mv`, `cp` and
//! `install` onto an existing file or folder, `dd of=` onto an existing file,
//! in-place edits (`sed -i`, `perl -i`, `ruby -i`, `gawk -i inplace`,
//! `sponge`), `git rm` and `git stash drop|clear`.
//!
//! The walker (`walk.rs`) reads the options and works out each final
//! destination the way the program does (`-t DIR`, `-T`, a last operand
//! that is a folder). The dry run here only reads the file system and, for
//! git, the index through read-only git and the stash reflog file. A
//! destination that does not exist is not an overwrite and is not listed.

use crate::deadline;
use crate::fsx::{self, Target};
use crate::gitro;
use crate::model::{Item, Listing};
use std::path::{Path, PathBuf};

/// How the program replaces what is at a destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// The entry at the path is replaced (`mv`, `install`, `cp
    /// --remove-destination`, `cp -l|-s`): a symlink there is replaced, not
    /// followed. A folder is listed with its contents.
    Replace,
    /// The file is opened and rewritten through a final symlink (`cp`,
    /// `dd of=`, `sponge`). Only a regular file loses anything.
    WriteThrough,
    /// `cp -r` of a folder into an existing folder: every file of the source
    /// tree that already exists at the destination is overwritten.
    Merge {
        source: PathBuf,
        /// `-L`: symlinks in the source are followed.
        follow: bool,
        /// `--remove-destination`: a destination link is replaced, not
        /// written through.
        replace: bool,
    },
    /// An in-place edit. `follow`: the edit goes through a final symlink
    /// (`sed --follow-symlinks`); otherwise a symlink is replaced by the
    /// edited regular file (GNU and BSD sed, perl, ruby, gawk).
    Edit { follow: bool },
}

#[derive(Debug, Clone)]
pub struct Dest {
    pub target: Target,
    pub mode: Mode,
}

/// The listing of one overwrite.
pub fn list(dests: &[Dest], how: &str) -> Listing {
    let mut out = Listing::default();
    for d in dests {
        if let Err(e) = deadline::check() {
            out.unlisted.push(e);
            return out;
        }
        let t = &d.target;
        match &d.mode {
            Mode::Replace => {
                let p = t.acted();
                let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
                if meta.is_dir() {
                    let mut tree = Listing::default();
                    crate::dryrun::walk_tree_pub(&p, Some(&t.lexical), &mut tree);
                    out.unlisted.extend(tree.unlisted);
                    out.items.extend(tree.items.into_iter().map(|i| tag(i, how)));
                } else {
                    out.items.push(tag(Item::path(crate::dryrun::kind_name(&meta), p, Some(&t.lexical)), how));
                }
            }
            Mode::WriteThrough => {
                let p = t.followed();
                if std::fs::metadata(&p).map(|m| m.is_file()).unwrap_or(false) {
                    out.items.push(tag(Item::path("file", p, Some(&t.lexical)), how));
                }
            }
            Mode::Edit { follow } => {
                let link = std::fs::symlink_metadata(&t.real)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                let p = t.followed();
                if !std::fs::metadata(&p).map(|m| m.is_file()).unwrap_or(false) {
                    continue; // the program fails on a missing file or a folder
                }
                if link && !follow {
                    // The link is replaced by the edited copy; the file it
                    // points to keeps its content.
                    out.items.push(tag(Item::path("link", t.real.clone(), Some(&t.lexical)), how));
                } else {
                    out.items.push(tag(Item::path("file", p, Some(&t.lexical)), how));
                }
            }
            Mode::Merge { source, follow, replace } => {
                merge(source, &t.followed(), *follow, *replace, how, &mut out);
            }
        }
    }
    out
}

/// `overwrite <kind> <path> (<how>)`.
fn tag(mut it: Item, how: &str) -> Item {
    it.line = format!("overwrite {} ({how})", it.line);
    it
}

/// `cp -r SOURCE DEST` where DEST is an existing folder: every non-folder
/// entry of the source tree whose counterpart exists in DEST.
fn merge(source: &Path, dest: &Path, follow: bool, replace: bool, how: &str, out: &mut Listing) {
    let meta = |p: &Path| {
        if follow {
            std::fs::metadata(p)
        } else {
            std::fs::symlink_metadata(p)
        }
    };
    let mut stack = vec![(source.to_path_buf(), dest.to_path_buf())];
    let mut count = 0usize;
    while let Some((s, d)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&s) else {
            out.unlisted.push(format!("{}: cannot be read", s.display()));
            continue;
        };
        let mut names: Vec<_> = rd.filter_map(|e| e.ok().map(|e| e.file_name())).collect();
        names.sort();
        for n in names {
            count += 1;
            if count > crate::dryrun::MAX_ENTRIES {
                out.unlisted.push(format!("{}: more than {} entries; the listing stopped", source.display(), crate::dryrun::MAX_ENTRIES));
                return;
            }
            if count.is_multiple_of(512) {
                if let Err(e) = deadline::check() {
                    out.unlisted.push(e);
                    return;
                }
            }
            let (sc, dc) = (s.join(&n), d.join(&n));
            let Ok(sm) = meta(&sc) else { continue };
            let Ok(dm) = std::fs::symlink_metadata(&dc) else { continue };
            let d_is_dir = std::fs::metadata(&dc).map(|m| m.is_dir()).unwrap_or(false);
            if sm.is_dir() {
                if d_is_dir {
                    stack.push((sc, fsx::canonical_prefix(&dc)));
                }
                // A folder onto a non-folder: cp refuses it.
                continue;
            }
            if d_is_dir && !dm.file_type().is_symlink() {
                continue; // a file onto a folder: cp refuses it
            }
            if dm.file_type().is_symlink() && sm.is_file() && !replace {
                let real = fsx::canonical_prefix(&dc);
                if std::fs::metadata(&real).map(|m| m.is_file()).unwrap_or(false) {
                    out.items.push(tag(Item::path("file", real, Some(&dc)), how));
                }
            } else {
                out.items.push(tag(Item::path(crate::dryrun::kind_name(&dm), dc, None), how));
            }
        }
    }
}

/// `git rm`: the tracked files the pathspecs match, read with `git
/// ls-files` (a superset when `-r` is missing and a pathspec names a folder:
/// git then refuses the whole command).
pub fn git_rm(cwd: &Path, pathspecs: &[String], cached: bool) -> Listing {
    if let Some(e) = gitro::env_problem() {
        return Listing::unlisted(format!("git rm: {e}"));
    }
    let run = || -> Result<Listing, String> {
        let mut out = Listing::default();
        let top = PathBuf::from(gitro::text(&gitro::run(cwd, &["rev-parse", "--show-toplevel"])?));
        let mut args: Vec<&str> = vec!["ls-files", "-z", "--full-name", "--cached", "--"];
        args.extend(pathspecs.iter().map(String::as_str));
        let names = gitro::run(cwd, &args)?;
        for name in names.split(|c| *c == 0).filter(|s| !s.is_empty()) {
            let name = String::from_utf8_lossy(name).into_owned();
            let real = fsx::resolve(&top, &name).real;
            let on_disk = std::fs::symlink_metadata(&real).ok();
            match on_disk {
                Some(m) if !cached => {
                    out.items.push(Item::path(&format!("git rm {}", crate::dryrun::kind_name(&m)), real, None));
                }
                Some(_) => out.items.push(Item::in_folder(
                    format!("untrack {} (git rm --cached: index only, the file stays)", real.display()),
                    &top,
                )),
                None => out.items.push(Item::in_folder(
                    format!("untrack {} (git rm: index only, the file is already missing)", real.display()),
                    &top,
                )),
            }
        }
        Ok(out)
    };
    run().unwrap_or_else(|e| Listing::unlisted(format!("git rm: {e}")))
}

/// `git stash drop [<stash>]` (`which = Some(n)`) or `git stash clear`
/// (`None`): the entries, read from the stash reflog file.
pub fn git_stash(cwd: &Path, which: Option<usize>) -> Listing {
    if let Some(e) = gitro::env_problem() {
        return Listing::unlisted(format!("git stash: {e}"));
    }
    let run = || -> Result<Listing, String> {
        let mut out = Listing::default();
        // The reflog of refs/stash, in the common git folder (shared by
        // worktrees). `--git-path` resolves it the way git does.
        let rel = gitro::text(&gitro::run(cwd, &["rev-parse", "--git-path", "logs/refs/stash"])?);
        let path = fsx::opened(cwd, &rel);
        let text = match std::fs::symlink_metadata(&path) {
            Err(_) => String::new(), // no stash: the command fails, nothing lost
            Ok(_) => fsx::read_regular_string(&path)?,
        };
        // Newest last in the file; stash@{0} is the newest.
        let entries: Vec<(String, String)> = text
            .lines()
            .rev()
            .filter_map(|l| {
                let (head, msg) = l.split_once('\t').unwrap_or((l, ""));
                let new = head.split(' ').nth(1)?;
                Some((new.to_string(), msg.to_string()))
            })
            .collect();
        let pick: Vec<usize> = match which {
            Some(n) if n < entries.len() => vec![n],
            Some(_) => vec![],
            None => (0..entries.len()).collect(),
        };
        for n in pick {
            let (sha, msg) = &entries[n];
            out.items.push(Item::in_folder(format!("stash stash@{{{n}}} at {sha}: {msg}"), cwd));
        }
        Ok(out)
    };
    run().unwrap_or_else(|e| Listing::unlisted(format!("git stash: {e}")))
}
