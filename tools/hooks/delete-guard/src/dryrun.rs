//! The dry run of each delete action: the exact list of what it deletes.
//!
//! Nothing here runs a program the command names or writes anything (review
//! finding H3). The lists come from the file system, from the guard's own
//! `find` (`find.rs`), from read-only git at a fixed path (`gitro.rs`), from
//! GET requests to the docker daemon (`docker.rs`) and from SQLite files
//! opened read-only by the guard's own library. Every path is listed by its
//! real location (finding H2).

use crate::docker::{self, Api};
use crate::find;
use crate::fsx::{self, Target};
use crate::gitro;
use crate::model::{DockerKind, Item, Listing, Op, RefChange, XargsSpec};
use crate::sql::{self, SqliteDelete};
use crate::deadline;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// A recursive listing stops here; the rest is reported as not listed.
pub const MAX_ENTRIES: usize = 100_000;
/// Most bytes of tracked files hashed to find changes in a working tree.
pub const MAX_HASHED: u64 = 1024 * 1024 * 1024;
/// Most commits listed for one ref change.
pub const MAX_COMMITS: usize = 1000;

pub struct Ctx {
    pub docker: Result<Box<dyn Api>, String>,
}

impl Ctx {
    pub fn system(home: &Path) -> Ctx {
        Ctx {
            docker: docker::socket_path(home)
                .map(|path| Box::new(docker::Socket { path }) as Box<dyn Api>),
        }
    }
}

pub fn list(op: &Op, ctx: &Ctx) -> Listing {
    if let Err(e) = deadline::check() {
        return Listing::unlisted(e);
    }
    match op {
        Op::Rm {
            targets,
            recursive,
            empty_dirs,
        } => rm(targets, *recursive, *empty_dirs),
        Op::Rmdir { targets, parents } => rmdir(targets, *parents),
        Op::Unlink { target } => unlink(target),
        Op::Find { cwd, spec } => find_list(cwd, spec),
        Op::Xargs { cwd, input, xargs } => xargs_list(cwd, input, xargs),
        Op::GitClean { cwd, args } => git_clean(cwd, args),
        Op::GitResetHard { cwd, target } => git_reset(cwd, target),
        Op::GitDiscard {
            cwd,
            source,
            paths,
            switch_to,
            staged,
        } => git_discard(cwd, source.as_deref(), paths.as_deref(), switch_to.as_deref(), *staged),
        Op::GitRefs { cwd, changes } => git_refs(cwd, changes),
        Op::Docker { kind } => match &ctx.docker {
            Ok(api) => docker_list(api.as_ref(), kind),
            Err(e) => Listing::unlisted(format!("docker: {e}")),
        },
        Op::Rsync {
            cwd,
            sources,
            dest,
            links,
        } => rsync(cwd, sources, dest, *links),
        Op::Truncate { targets, how } => truncate(targets, how),
        Op::Sqlite { db, statements } => sqlite(db, statements),
        Op::Overwrite { dests, how } => crate::overwrite::list(dests, how),
        Op::GitRm { cwd, pathspecs, cached } => crate::overwrite::git_rm(cwd, pathspecs, *cached),
        Op::GitStash { cwd, which } => crate::overwrite::git_stash(cwd, *which),
        Op::External { line, why } => Listing::items(vec![Item::external(line.clone(), why)]),
        Op::Unlisted { what, why } => Listing::unlisted(format!("{what}: {why}")),
    }
}

pub fn kind_name(meta: &std::fs::Metadata) -> &'static str {
    kind_of(meta)
}

/// `walk_tree` for the overwrite listing.
pub fn walk_tree_pub(root: &Path, written: Option<&PathBuf>, out: &mut Listing) -> bool {
    walk_tree(root, written, out)
}

fn kind_of(meta: &std::fs::Metadata) -> &'static str {
    let ft = meta.file_type();
    if ft.is_symlink() {
        "link"
    } else if ft.is_dir() {
        "dir"
    } else if ft.is_file() {
        "file"
    } else {
        "other"
    }
}

/// Every entry of a tree, the root included, without following symlinks.
/// `root` must be a real path. Returns false when the root does not exist.
fn walk_tree(root: &Path, written: Option<&PathBuf>, out: &mut Listing) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return false;
    };
    out.items
        .push(Item::path(kind_of(&meta), root.to_path_buf(), written));
    if !meta.is_dir() {
        return true;
    }
    let mut stack = vec![root.to_path_buf()];
    let mut count = 0usize;
    while let Some(dir) = stack.pop() {
        match std::fs::read_dir(&dir) {
            Ok(rd) => {
                let mut children: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
                children.sort();
                for c in children {
                    count += 1;
                    if count > MAX_ENTRIES {
                        out.unlisted.push(format!(
                            "{}: more than {MAX_ENTRIES} entries; the listing stopped",
                            root.display()
                        ));
                        return true;
                    }
                    if count.is_multiple_of(512) {
                        if let Err(e) = deadline::check() {
                            out.unlisted.push(e);
                            return true;
                        }
                    }
                    let Ok(m) = std::fs::symlink_metadata(&c) else { continue };
                    out.items.push(Item::path(kind_of(&m), c.clone(), None));
                    if m.is_dir() {
                        stack.push(c);
                    }
                }
            }
            Err(e) => out
                .unlisted
                .push(format!("{}: cannot be read ({e})", dir.display())),
        }
    }
    true
}

fn is_empty_dir(p: &Path) -> bool {
    std::fs::read_dir(p)
        .map(|mut rd| rd.next().is_none())
        .unwrap_or(false)
}

fn rm(targets: &[Target], recursive: bool, empty_dirs: bool) -> Listing {
    let mut out = Listing::default();
    for t in targets {
        if t.dot_last {
            continue; // rm refuses `.` and `..`
        }
        let p = t.acted();
        let written = Some(&t.lexical);
        match std::fs::symlink_metadata(&p) {
            Err(_) => out.items.push(Item::path("absent", p, written)),
            Ok(meta) if meta.is_dir() => {
                if recursive {
                    walk_tree(&p, written, &mut out);
                } else if empty_dirs && is_empty_dir(&p) {
                    out.items.push(Item::path("dir", p, written));
                }
                // A folder without -r (or not empty with -d): rm refuses it.
            }
            Ok(meta) => out.items.push(Item::path(kind_of(&meta), p, written)),
        }
    }
    out
}

fn rmdir(targets: &[Target], parents: bool) -> Listing {
    let mut out = Listing::default();
    let mut removed: BTreeSet<PathBuf> = BTreeSet::new();
    for t in targets {
        if t.dot_last {
            continue;
        }
        let mut cur_written = PathBuf::from(&t.written);
        let mut cur = t.acted();
        let mut first = true;
        loop {
            let is_dir = std::fs::symlink_metadata(&cur)
                .map(|m| m.is_dir())
                .unwrap_or(false);
            if !is_dir {
                if first && std::fs::symlink_metadata(&cur).is_err() {
                    out.items
                        .push(Item::path("absent", cur.clone(), Some(&t.lexical)));
                }
                break;
            }
            let empty = std::fs::read_dir(&cur)
                .map(|rd| rd.filter_map(|e| e.ok()).all(|e| removed.contains(&e.path())))
                .unwrap_or(false);
            if !empty {
                break;
            }
            out.items.push(Item::path(
                "dir",
                cur.clone(),
                if first { Some(&t.lexical) } else { None },
            ));
            removed.insert(cur.clone());
            first = false;
            if !parents {
                break;
            }
            // `rmdir -p a/b/c` removes the written parents, resolved by the
            // kernel from the real working folder.
            match cur_written.parent() {
                Some(p) if !p.as_os_str().is_empty() && p != Path::new("/") && p != Path::new(".") => {
                    cur_written = p.to_path_buf();
                    cur = cur.parent().map(Path::to_path_buf).unwrap_or_default();
                }
                _ => break,
            }
        }
    }
    out
}

fn unlink(t: &Target) -> Listing {
    let p = t.real.clone();
    match std::fs::symlink_metadata(&p) {
        Err(_) => Listing::items(vec![Item::path("absent", p, Some(&t.lexical))]),
        Ok(m) if m.is_dir() => Listing::default(),
        Ok(m) => Listing::items(vec![Item::path(kind_of(&m), p, Some(&t.lexical))]),
    }
}

fn truncate(targets: &[Target], how: &str) -> Listing {
    let mut out = Listing::default();
    for t in targets {
        // Truncation follows the last component; only an existing regular
        // file with content loses anything.
        let p = t.followed();
        if let Ok(m) = std::fs::metadata(&p) {
            if m.is_file() && m.len() > 0 {
                let mut it = Item::path("truncate", p, Some(&t.lexical));
                it.line.push_str(&format!(" ({how})"));
                out.items.push(it);
            }
        }
    }
    out
}

/// The listing of one `rm|rmdir|unlink` run with `paths` (already real or
/// resolved against `cwd`).
fn delete_program(program: &str, args: &[String], cwd: &Path, operands: &[String]) -> Listing {
    let (mut recursive, mut empty_dirs, mut parents) = (false, false, false);
    let mut fixed = Vec::new();
    let mut ended = false;
    for a in args {
        if !ended && a == "--" {
            ended = true;
        } else if !ended && a.starts_with('-') && a.len() > 1 {
            recursive |= a == "--recursive" || (!a.starts_with("--") && (a.contains('r') || a.contains('R')));
            empty_dirs |= a == "--dir" || (!a.starts_with("--") && a.contains('d'));
            parents |= a == "--parents" || (!a.starts_with("--") && a.contains('p'));
        } else {
            fixed.push(a.clone());
        }
    }
    let targets: Vec<Target> = fixed
        .iter()
        .chain(operands.iter())
        .map(|o| fsx::resolve(cwd, o))
        .collect();
    match program {
        "rm" => rm(&targets, recursive, empty_dirs),
        "rmdir" => rmdir(&targets, parents),
        _ => {
            let mut l = Listing::default();
            for t in &targets {
                l.extend(unlink(t));
            }
            l
        }
    }
}

fn find_list(cwd: &Path, spec: &find::Spec) -> Listing {
    let hits = spec.run_in(cwd);
    let mut out = Listing::default();
    out.unlisted.extend(hits.unlisted.iter().cloned());
    // -delete: post-order; a folder goes only when everything in it went.
    let mut deleted: BTreeSet<PathBuf> = BTreeSet::new();
    for p in &hits.deleted {
        let Ok(m) = std::fs::symlink_metadata(p) else { continue };
        if m.is_dir() {
            let all_gone = std::fs::read_dir(p)
                .map(|rd| rd.filter_map(|e| e.ok()).all(|e| deleted.contains(&e.path())))
                .unwrap_or(false);
            if !all_gone {
                continue;
            }
        }
        deleted.insert(p.clone());
        out.items.push(Item::path(kind_of(&m), p.clone(), None));
    }
    for ed in &spec.execs {
        let paths: Vec<&PathBuf> = hits
            .exec
            .iter()
            .filter(|(id, _)| *id == ed.id)
            .map(|(_, p)| p)
            .collect();
        if paths.is_empty() {
            continue; // with no match the command never runs
        }
        let ops: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        if ed.in_dir {
            // Fixed operands resolve against each found file's folder.
            for p in &paths {
                let dir = p.parent().unwrap_or(Path::new("/"));
                out.extend(delete_program(&ed.program, &ed.args, dir, &[p.to_string_lossy().into_owned()]));
            }
        } else {
            out.extend(delete_program(&ed.program, &ed.args, cwd, &ops));
        }
    }
    out
}

/// Split xargs input the way xargs does.
pub fn xargs_split(input: &[u8], spec: &XargsSpec) -> Result<Vec<String>, String> {
    let text = String::from_utf8_lossy(input).into_owned();
    let mut items: Vec<String> = if spec.null {
        text.split('\0').filter(|s| !s.is_empty()).map(String::from).collect()
    } else if let Some(d) = spec.delimiter {
        text.split(d).filter(|s| !s.is_empty()).map(String::from).collect()
    } else if spec.replace.is_some() {
        text.lines()
            .map(|l| l.trim_start().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    } else {
        // Blanks separate items; single and double quotes and backslash
        // escape, as in POSIX xargs.
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut started = false;
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            match c {
                ' ' | '\t' | '\n' => {
                    if started {
                        out.push(std::mem::take(&mut cur));
                        started = false;
                    }
                }
                '\'' | '"' => {
                    started = true;
                    loop {
                        match chars.next() {
                            Some(q) if q == c => break,
                            Some('\n') | None => return Err("xargs input has an unmatched quote".into()),
                            Some(o) => cur.push(o),
                        }
                    }
                }
                '\\' => {
                    started = true;
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                }
                o => {
                    started = true;
                    cur.push(o);
                }
            }
        }
        if started {
            out.push(cur);
        }
        out
    };
    if let Some(eof) = &spec.eof {
        if let Some(pos) = items.iter().position(|i| i == eof) {
            items.truncate(pos);
        }
    }
    Ok(items)
}

fn xargs_list(cwd: &Path, input: &[u8], spec: &XargsSpec) -> Listing {
    let items = match xargs_split(input, spec) {
        Ok(i) => i,
        Err(e) => return Listing::unlisted(e),
    };
    let mut lines: Vec<Vec<String>> = Vec::new();
    if let Some(r) = &spec.replace {
        for it in &items {
            lines.push(spec.command.iter().map(|a| a.replace(r.as_str(), it)).collect());
        }
    } else if !items.is_empty() || !spec.no_run_if_empty {
        // GNU xargs runs the command once with no input unless -r is given
        // (review finding M4); BSD xargs does not. The fixed operands are
        // listed on every platform.
        lines.push(spec.command.iter().cloned().chain(items.iter().cloned()).collect());
    }
    let mut out = Listing::default();
    for line in lines {
        let name = crate::walk::program_name(&line[0]);
        out.extend(delete_program(&name, &line[1..], cwd, &[]));
    }
    out
}

// ---- git ------------------------------------------------------------------

fn git_unquote(s: &str) -> String {
    let Some(inner) = s.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return s.to_string();
    };
    let mut out = Vec::new();
    let b = inner.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            let n = b[i + 1];
            match n {
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'"' | b'\\' => out.push(n),
                b'0'..=b'7' if i + 3 < b.len() + 1 => {
                    let oct = std::str::from_utf8(&b[i + 1..(i + 4).min(b.len())]).unwrap_or("0");
                    out.push(u8::from_str_radix(oct, 8).unwrap_or(b'?'));
                    i += 2;
                }
                o => out.push(o),
            }
            i += 2;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn git_clean(cwd: &Path, args: &[String]) -> Listing {
    if let Some(e) = gitro::env_problem() {
        return Listing::unlisted(format!("git clean: {e}"));
    }
    let mut a: Vec<&str> = vec!["clean", "--dry-run"];
    a.extend(args.iter().map(String::as_str));
    let out = match gitro::run(cwd, &a) {
        Ok(o) => o,
        Err(e) => return Listing::unlisted(format!("git clean --dry-run: {e}")),
    };
    let mut listing = Listing::default();
    for line in String::from_utf8_lossy(&out).lines() {
        let Some(rest) = line.strip_prefix("Would remove ") else {
            continue;
        };
        let rel = git_unquote(rest);
        let t = fsx::resolve(cwd, rel.trim_end_matches('/'));
        if !walk_tree(&t.real, None, &mut listing) {
            // Never drop a path git would remove: the list would be short.
            listing.unlisted.push(format!(
                "git clean would remove {rel}, which the guard does not find at {}",
                t.real.display()
            ));
        }
    }
    listing
}

fn toplevel(cwd: &Path) -> Result<PathBuf, String> {
    gitro::run(cwd, &["rev-parse", "--show-toplevel"]).map(|t| PathBuf::from(gitro::text(&t)))
}

fn commit_of(cwd: &Path, rev: &str) -> Result<String, String> {
    match gitro::run_optional(cwd, &["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{rev}^{{commit}}")])? {
        Some(o) => Ok(gitro::text(&o)),
        None => Err(format!("{rev} is not a commit")),
    }
}

fn nul_names(b: &[u8]) -> Vec<String> {
    b.split(|c| *c == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// Tracked files whose working-tree content differs from the index: the
/// guard hashes the files itself, without git's clean filters (a file a
/// filter would normalise counts as changed, so the list can be longer than
/// what is lost, never shorter).
fn worktree_changed(top: &Path, dir: &Path, pathspecs: &[String]) -> Result<Vec<PathBuf>, String> {
    let format = gitro::text(&gitro::run(top, &["rev-parse", "--show-object-format"])?);
    let mut args: Vec<&str> = vec!["ls-files", "-s", "-z", "--full-name", "--"];
    args.extend(pathspecs.iter().map(String::as_str));
    let out = gitro::run(dir, &args)?;
    let mut changed = Vec::new();
    let mut hashed = 0u64;
    for (n, rec) in out.split(|c| *c == 0).filter(|s| !s.is_empty()).enumerate() {
        if n % 256 == 0 {
            deadline::check()?;
        }
        let rec = String::from_utf8_lossy(rec);
        let Some((meta, path)) = rec.split_once('\t') else { continue };
        let mut parts = meta.split(' ');
        let (Some(mode), Some(oid)) = (parts.next(), parts.next()) else { continue };
        let p = top.join(path);
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            continue; // missing: the reset restores it, nothing is lost
        };
        let content = match mode {
            "160000" => continue,
            "120000" => {
                if !m.file_type().is_symlink() {
                    changed.push(p);
                    continue;
                }
                use std::os::unix::ffi::OsStrExt;
                std::fs::read_link(&p)
                    .map_err(|e| format!("{}: {e}", p.display()))?
                    .as_os_str()
                    .as_bytes()
                    .to_vec()
            }
            _ => {
                if !m.is_file() {
                    changed.push(p);
                    continue;
                }
                hashed += m.len();
                if hashed > MAX_HASHED {
                    return Err(format!("the working tree has more than {MAX_HASHED} bytes of tracked files"));
                }
                std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?
            }
        };
        if blob_id(&format, &content) != oid {
            changed.push(p);
        }
    }
    Ok(changed)
}

fn blob_id(format: &str, data: &[u8]) -> String {
    let header = format!("blob {}\0", data.len());
    if format == "sha256" {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(header.as_bytes());
        h.update(data);
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    } else {
        use sha1::{Digest, Sha1};
        let mut h = Sha1::new();
        h.update(header.as_bytes());
        h.update(data);
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// Files whose local changes are lost. Pathspecs are relative to `dir`
/// (the working folder of the command); without pathspecs the whole tree
/// counts and `dir` should be the top of the work tree.
fn changed_items(top: &Path, dir: &Path, kind: &str, staged_against: Option<&str>, pathspecs: &[String], out: &mut Listing) -> Result<(), String> {
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    if let Some(commit) = staged_against {
        let mut a: Vec<&str> = vec!["diff-index", "--cached", "--name-only", "-z", "--no-renames", "--no-ext-diff", "--no-textconv", commit, "--"];
        a.extend(pathspecs.iter().map(String::as_str));
        for n in nul_names(&gitro::run(dir, &a)?) {
            seen.insert(top.join(n));
        }
    }
    for p in worktree_changed(top, dir, pathspecs)? {
        seen.insert(p);
    }
    for p in seen {
        let real = fsx::resolve(top, &p.to_string_lossy()).real;
        out.items.push(Item::path(kind, real, None));
    }
    Ok(())
}

fn untracked_overwritten(top: &Path, commit: &str, out: &mut Listing) -> Result<(), String> {
    let tree = gitro::run(top, &["ls-tree", "-r", "-z", "--name-only", commit])?;
    let tracked = gitro::run(top, &["ls-files", "-z"])?;
    let tracked: BTreeSet<String> = nul_names(&tracked).into_iter().collect();
    for name in nul_names(&tree) {
        if tracked.contains(&name) {
            continue;
        }
        let p = top.join(&name);
        if std::fs::symlink_metadata(&p).is_ok() {
            out.items.push(Item::path("overwrite untracked", fsx::resolve(top, &name).real, None));
        }
    }
    Ok(())
}

fn git_reset(cwd: &Path, target: &str) -> Listing {
    let mut out = Listing::default();
    if let Some(e) = gitro::env_problem() {
        return Listing::unlisted(format!("git reset --hard: {e}"));
    }
    let run = || -> Result<Listing, String> {
        let mut out = Listing::default();
        let top = toplevel(cwd)?;
        let commit = commit_of(cwd, target)?;
        changed_items(&top, &top, "reset", Some(&commit), &[], &mut out)?;
        untracked_overwritten(&top, &commit, &mut out)?;
        let revs = gitro::run(cwd, &["rev-list", &format!("{commit}..HEAD")])?;
        let shas: Vec<String> = String::from_utf8_lossy(&revs).lines().map(String::from).collect();
        if shas.len() > MAX_COMMITS {
            out.unlisted.push(format!("{} commits leave the current branch", shas.len()));
        }
        for sha in shas.iter().take(MAX_COMMITS) {
            out.items.push(Item::in_folder(format!("commit {sha} leaves the current branch"), cwd));
        }
        Ok(out)
    };
    match run() {
        Ok(l) => out.extend(l),
        Err(e) => out.unlisted.push(format!("git reset --hard {target}: {e}")),
    }
    out
}

fn git_discard(cwd: &Path, source: Option<&str>, paths: Option<&[String]>, switch_to: Option<&str>, staged: bool) -> Listing {
    if let Some(e) = gitro::env_problem() {
        return Listing::unlisted(format!("git: {e}"));
    }
    let run = || -> Result<Listing, String> {
        let mut out = Listing::default();
        let top = toplevel(cwd)?;
        let specs: Vec<String> = paths.unwrap_or(&[]).to_vec();
        let dir = if paths.is_some() { cwd } else { top.as_path() };
        let head = commit_of(cwd, "HEAD")?;
        if let Some(s) = source {
            commit_of(cwd, s)?;
        }
        // Lost: local changes (staged ones too when the index is reset) to
        // the files the command rewrites.
        changed_items(&top, dir, "discard", staged.then_some(head.as_str()), &specs, &mut out)?;
        if let Some(sw) = switch_to {
            let c = commit_of(cwd, sw)?;
            untracked_overwritten(&top, &c, &mut out)?;
        }
        Ok(out)
    };
    run().unwrap_or_else(|e| Listing::unlisted(format!("git: {e}")))
}

fn git_refs(cwd: &Path, changes: &[RefChange]) -> Listing {
    if let Some(e) = gitro::env_problem() {
        return Listing::unlisted(format!("git: {e}"));
    }
    let mut out = Listing::default();
    for c in changes {
        let (refname, shown) = match c {
            RefChange::Delete { refname, shown } | RefChange::Set { refname, shown, .. } => (refname, shown),
        };
        let old = match gitro::run_optional(cwd, &["rev-parse", "--verify", "--quiet", "--end-of-options", refname]) {
            Ok(o) => o.map(|b| gitro::text(&b)),
            Err(e) => {
                out.unlisted.push(format!("{shown}: {e}"));
                continue;
            }
        };
        match (c, old) {
            (RefChange::Delete { .. }, Some(sha)) => out.items.push(Item::in_folder(format!("{shown} at {sha}"), cwd)),
            (RefChange::Delete { .. }, None) => out.items.push(Item::in_folder(format!("absent {shown}"), cwd)),
            (RefChange::Set { .. }, None) => {} // a new ref replaces nothing
            (RefChange::Set { to, .. }, Some(sha)) => {
                let new = match commit_of(cwd, to) {
                    Ok(n) => n,
                    Err(e) => {
                        out.unlisted.push(format!("{shown}: {e}"));
                        continue;
                    }
                };
                if new == sha {
                    continue;
                }
                out.items.push(Item::in_folder(format!("{shown} at {sha} moves to {new}"), cwd));
                match gitro::run(cwd, &["rev-list", &format!("{new}..{sha}")]) {
                    Ok(revs) => {
                        let shas: Vec<String> = String::from_utf8_lossy(&revs).lines().map(String::from).collect();
                        if shas.len() > MAX_COMMITS {
                            out.unlisted.push(format!("{} commits leave {shown}", shas.len()));
                        }
                        for s in shas.iter().take(MAX_COMMITS) {
                            out.items.push(Item::in_folder(format!("commit {s} leaves {shown}"), cwd));
                        }
                    }
                    Err(e) => out.unlisted.push(e),
                }
            }
        }
    }
    out
}

// ---- docker ---------------------------------------------------------------

fn docker_list(api: &dyn Api, kind: &DockerKind) -> Listing {
    let mut l = Listing::default();
    let volume = |name: &str| Item::external(format!("volume {name}"), "docker volume data is outside the allowed folders");
    let get = |path: &str| -> Result<Option<Value>, String> {
        match api.get(path)? {
            (200, v) => Ok(Some(v)),
            (404, _) => Ok(None),
            (s, v) => Err(format!("docker API {path}: status {s}: {v}")),
        }
    };
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match kind {
        DockerKind::Containers { names, volumes } => {
            for n in names {
                match get(&format!("/containers/{}/json", docker::enc(n))) {
                    Ok(Some(v)) => {
                        let id = s(&v, "Id");
                        l.items.push(Item::other(format!(
                            "container {} {}",
                            s(&v, "Name").trim_start_matches('/'),
                            &id[..id.len().min(12)]
                        )));
                        if *volumes {
                            for m in v.get("Mounts").and_then(Value::as_array).into_iter().flatten() {
                                let name = s(m, "Name");
                                // -v removes anonymous volumes only.
                                if s(m, "Type") == "volume" && name.len() == 64 && name.chars().all(|c| c.is_ascii_hexdigit()) {
                                    l.items.push(volume(&name));
                                }
                            }
                        }
                    }
                    Ok(None) => l.items.push(Item::other(format!("absent container {n}"))),
                    Err(e) => l.unlisted.push(e),
                }
            }
        }
        DockerKind::Images { names } => {
            for n in names {
                match get(&format!("/images/{}/json", docker::enc(n))) {
                    Ok(Some(v)) => l.items.push(Item::other(format!("image {n} {}", s(&v, "Id")))),
                    Ok(None) => l.items.push(Item::other(format!("absent image {n}"))),
                    Err(e) => l.unlisted.push(e),
                }
            }
        }
        DockerKind::Volumes { names } => {
            for n in names {
                match get(&format!("/volumes/{}", docker::enc(n))) {
                    Ok(Some(_)) => l.items.push(volume(n)),
                    Ok(None) => l.items.push(Item::other(format!("absent volume {n}"))),
                    Err(e) => l.unlisted.push(e),
                }
            }
        }
        DockerKind::Networks { names } => {
            for n in names {
                match get(&format!("/networks/{}", docker::enc(n))) {
                    Ok(Some(v)) => {
                        let id = s(&v, "Id");
                        l.items.push(Item::other(format!("network {n} {}", &id[..id.len().min(12)])))
                    }
                    Ok(None) => l.items.push(Item::other(format!("absent network {n}"))),
                    Err(e) => l.unlisted.push(e),
                }
            }
        }
        DockerKind::Prune { what, args } => docker_prune(&get, what, args, &mut l),
    }
    l
}

type Get<'a> = dyn Fn(&str) -> Result<Option<Value>, String> + 'a;

fn docker_prune(get: &Get, what: &str, args: &[String], l: &mut Listing) {
    // `-a` also inside a short cluster such as `-af` (R2-M5).
    let all = args.iter().any(|a| {
        a == "--all" || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains('a'))
    });
    let mut labels: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let f = if args[i] == "--filter" {
            i += 1;
            args.get(i).cloned()
        } else {
            args[i].strip_prefix("--filter=").map(String::from)
        };
        if let Some(f) = f {
            match f.strip_prefix("label=") {
                Some(v) => labels.push(v.to_string()),
                None => {
                    l.unlisted.push(format!("docker {what} prune --filter {f}: only label filters are listed"));
                    return;
                }
            }
        }
        i += 1;
    }
    let filters = |mut m: BTreeMap<&str, Vec<String>>| {
        if !labels.is_empty() {
            m.insert("label", labels.clone());
        }
        docker::enc(&serde_json::to_string(&m).unwrap_or_default())
    };
    let arr = |r: Result<Option<Value>, String>, l: &mut Listing| -> Vec<Value> {
        match r {
            Ok(Some(Value::Array(a))) => a,
            Ok(Some(v)) => v.get("Volumes").and_then(Value::as_array).cloned().unwrap_or_default(),
            Ok(None) => vec![],
            Err(e) => {
                l.unlisted.push(e);
                vec![]
            }
        }
    };
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let containers = |l: &mut Listing| {
        let f = filters(BTreeMap::from([("status", vec!["exited".into(), "created".into(), "dead".into()])]));
        for c in arr(get(&format!("/containers/json?all=1&filters={f}")), l) {
            let id = s(&c, "Id");
            let name = c.get("Names").and_then(|n| n.get(0)).and_then(Value::as_str).unwrap_or("").trim_start_matches('/').to_string();
            l.items.push(Item::other(format!("container {name} {}", &id[..id.len().min(12)])));
        }
    };
    let images = |l: &mut Listing| {
        if all {
            l.unlisted.push("docker image prune -a: the images no container uses are not listed".into());
            return;
        }
        let f = filters(BTreeMap::from([("dangling", vec!["true".into()])]));
        for im in arr(get(&format!("/images/json?filters={f}")), l) {
            l.items.push(Item::other(format!("image {}", s(&im, "Id"))));
        }
    };
    let networks = |l: &mut Listing| {
        let f = filters(BTreeMap::from([("dangling", vec!["true".into()])]));
        for n in arr(get(&format!("/networks?filters={f}")), l) {
            let name = s(&n, "Name");
            if !matches!(name.as_str(), "bridge" | "host" | "none") {
                l.items.push(Item::other(format!("network {name}")));
            }
        }
    };
    let volumes = |l: &mut Listing| {
        // API 1.42 and later remove only anonymous volumes unless --all.
        let anonymous_only = !all
            && match get("/version") {
                Ok(Some(v)) => {
                    let ver = s(&v, "ApiVersion");
                    let mut p = ver.split('.').map(|x| x.parse::<u32>().unwrap_or(0));
                    (p.next().unwrap_or(0), p.next().unwrap_or(0)) >= (1, 42)
                }
                _ => false,
            };
        let f = filters(BTreeMap::from([("dangling", vec!["true".into()])]));
        for v in arr(get(&format!("/volumes?filters={f}")), l) {
            let anon = v.get("Labels").and_then(|x| x.get("com.docker.volume.anonymous")).is_some();
            if anonymous_only && !anon {
                continue;
            }
            l.items.push(Item::external(format!("volume {}", s(&v, "Name")), "docker volume data is outside the allowed folders"));
        }
    };
    match what {
        "container" => containers(l),
        "image" => images(l),
        "network" => networks(l),
        "volume" => volumes(l),
        "system" => {
            containers(l);
            networks(l);
            images(l);
            if args.iter().any(|a| a == "--volumes") {
                volumes(l);
            }
            l.unlisted.push("docker system prune also removes build cache, which the API does not list".into());
        }
        _ => l.unlisted.push(format!("docker {what} prune removes build cache, which the API does not list")),
    }
}

// ---- rsync ----------------------------------------------------------------

#[derive(PartialEq, Eq, Clone, Copy)]
enum Kind {
    Dir,
    Other,
}

/// Relative paths of a source tree with their kind, as rsync sends them.
fn source_tree(root: &Path, links: bool, rel: &Path, out: &mut BTreeMap<PathBuf, Kind>) -> Result<(), String> {
    deadline::check()?;
    let rd = std::fs::read_dir(root).map_err(|e| format!("rsync source {}: {e}", root.display()))?;
    for e in rd.flatten() {
        let p = e.path();
        let r = rel.join(e.file_name());
        let m = std::fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
        if m.file_type().is_symlink() && !links {
            return Err("the source has symlinks and the command has no -l or -a".into());
        }
        if m.is_dir() {
            out.insert(r.clone(), Kind::Dir);
            source_tree(&p, links, &r, out)?;
        } else {
            out.insert(r, Kind::Other);
        }
        if out.len() > MAX_ENTRIES {
            return Err(format!("the source has more than {MAX_ENTRIES} entries"));
        }
    }
    Ok(())
}

fn rsync(cwd: &Path, sources: &[String], dest: &str, links: bool) -> Listing {
    let dest_t = fsx::resolve(cwd, dest);
    let dest_real = dest_t.followed();
    let mut l = Listing::default();
    if !dest_real.is_dir() {
        return l; // nothing to delete in a destination that is not a folder
    }
    // Each source names the part of the destination it synchronises.
    let mut scopes: BTreeMap<PathBuf, BTreeMap<PathBuf, Kind>> = BTreeMap::new();
    for s in sources {
        let st = fsx::resolve(cwd, s);
        let src = st.followed();
        let Ok(m) = std::fs::metadata(&src) else { continue };
        let (scope, root) = if s.ends_with('/') {
            (PathBuf::new(), src.clone())
        } else {
            let name = PathBuf::from(src.file_name().unwrap_or_default());
            (name, src.clone())
        };
        let tree = scopes.entry(scope.clone()).or_default();
        if !m.is_dir() {
            if !scope.as_os_str().is_empty() {
                tree.insert(PathBuf::new(), Kind::Other);
            }
            continue;
        }
        tree.insert(PathBuf::new(), Kind::Dir);
        if let Err(e) = source_tree(&root, links, Path::new(""), tree) {
            return Listing::unlisted(format!("rsync: {e}"));
        }
    }
    for (scope, tree) in &scopes {
        let base = dest_real.join(scope);
        let Ok(bm) = std::fs::symlink_metadata(&base) else { continue };
        if tree.get(Path::new("")) == Some(&Kind::Other) {
            if bm.is_dir() {
                walk_tree(&base, None, &mut l); // a file replaces the folder
            }
            continue;
        }
        if !bm.is_dir() {
            l.items.push(Item::path(kind_of(&bm), base.clone(), None));
            continue;
        }
        let mut stack = vec![PathBuf::new()];
        while let Some(rel) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(base.join(&rel)) else { continue };
            for e in rd.flatten() {
                let r = rel.join(e.file_name());
                let p = base.join(&r);
                let Ok(m) = std::fs::symlink_metadata(&p) else { continue };
                match (tree.get(&r), m.is_dir()) {
                    (None, _) | (Some(Kind::Other), true) => {
                        walk_tree(&p, None, &mut l);
                    }
                    (Some(Kind::Dir), false) => l.items.push(Item::path(kind_of(&m), p, None)),
                    (Some(Kind::Dir), true) => stack.push(r),
                    (Some(Kind::Other), false) => {}
                }
            }
        }
    }
    l
}

// ---- sqlite ---------------------------------------------------------------

fn sqlite(db: &Target, statements: &[String]) -> Listing {
    let mut l = Listing::default();
    let path = db.followed();
    if !path.exists() {
        return l; // a new empty database: nothing to delete
    }
    let shown = path.clone();
    let conn = match rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(c) => c,
        Err(e) => return Listing::unlisted(format!("{}: cannot open read-only ({e})", shown.display())),
    };
    let _ = conn.execute_batch("PRAGMA query_only = 1;");
    conn.progress_handler(10_000, Some(|| deadline::remaining().is_zero()));
    let query = |q: &str| -> Result<Vec<String>, String> {
        let mut st = conn.prepare(q).map_err(|e| format!("{q}: {e}"))?;
        let rows = st
            .query_map([], |r| {
                let v: rusqlite::types::Value = r.get(0)?;
                Ok(match v {
                    rusqlite::types::Value::Integer(i) => i.to_string(),
                    rusqlite::types::Value::Text(t) => t,
                    other => format!("{other:?}"),
                })
            })
            .map_err(|e| format!("{q}: {e}"))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| format!("{q}: {e}"))
    };
    let quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let bare = |t: &str| {
        t.rsplit('.')
            .next()
            .unwrap_or(t)
            .trim_matches(|c| c == '"' || c == '`' || c == '[' || c == ']')
            .to_string()
    };
    let path_item = |line: String| Item {
        line,
        paths: vec![shown.clone()],
        external: None,
        location: None,
    };
    for text in statements {
        let Ok(parsed) = sql::statements(text) else {
            l.unlisted.push(format!("SQL cannot be read: {text}"));
            continue;
        };
        for st in parsed {
            match sql::sqlite_delete(&st) {
                SqliteDelete::Rows { table, select } | SqliteDelete::Updates { table, select } => {
                    let verb = if st.first_word() == "UPDATE" { "update row" } else { "row" };
                    // Triggers and ON DELETE/UPDATE actions change more rows.
                    let side = format!(
                        "SELECT (SELECT count(*) FROM sqlite_master WHERE type='trigger' AND tbl_name={t}) + \
                         (SELECT count(*) FROM sqlite_master m, pragma_foreign_key_list(m.name) f \
                          WHERE f.\"table\"={t} AND (f.on_delete IN ('CASCADE','SET NULL','SET DEFAULT') OR f.on_update IN ('CASCADE','SET NULL','SET DEFAULT')))",
                        t = quote(&bare(&table))
                    );
                    match query(&side) {
                        Ok(n) if n.first().map(String::as_str) == Some("0") => {}
                        Ok(_) => l.unlisted.push(format!("{}: table {table} has triggers or foreign-key actions", shown.display())),
                        Err(e) => l.unlisted.push(e),
                    }
                    match query(&select) {
                        Ok(rows) => {
                            for r in rows {
                                l.items.push(path_item(format!("{verb} {} {table} rowid={r}", shown.display())));
                            }
                        }
                        Err(e) => l.unlisted.push(e),
                    }
                }
                SqliteDelete::Drop { kind, name, if_exists } => {
                    let exists = query(&format!(
                        "SELECT count(*) FROM sqlite_master WHERE type={} AND name={}",
                        quote(&kind.to_ascii_lowercase()),
                        quote(&bare(&name))
                    ));
                    match exists {
                        Ok(n) if n.first().map(String::as_str) == Some("0") => {
                            if !if_exists {
                                l.items.push(path_item(format!("absent {} {} {name}", kind.to_ascii_lowercase(), shown.display())));
                            }
                        }
                        Ok(_) => {
                            let detail = if kind == "TABLE" {
                                match query(&format!("SELECT count(*) FROM {name}")) {
                                    Ok(n) => format!(" ({} rows)", n.first().cloned().unwrap_or_default()),
                                    Err(e) => {
                                        l.unlisted.push(e);
                                        String::new()
                                    }
                                }
                            } else {
                                String::new()
                            };
                            l.items.push(path_item(format!("{} {} {name}{detail}", kind.to_ascii_lowercase(), shown.display())));
                        }
                        Err(e) => l.unlisted.push(e),
                    }
                }
                SqliteDelete::Insert { table } => {
                    // A plain INSERT deletes rows through a trigger on the
                    // table, a REPLACE conflict clause in its definition, or
                    // (through REPLACE) a foreign-key action (R2-M4).
                    let t = quote(&bare(&table));
                    let side = format!(
                        "SELECT (SELECT count(*) FROM sqlite_master WHERE type='trigger' AND tbl_name={t}) + \
                         (SELECT count(*) FROM sqlite_master WHERE type='table' AND name={t} AND upper(sql) LIKE '%REPLACE%')"
                    );
                    match query(&side) {
                        Ok(n) if n.first().map(String::as_str) == Some("0") => {}
                        Ok(_) => l.unlisted.push(format!(
                            "{}: INSERT into {table} can delete rows (the table has a trigger or a REPLACE conflict clause)",
                            shown.display()
                        )),
                        Err(e) => l.unlisted.push(e),
                    }
                }
                SqliteDelete::Unlisted(why) => l.unlisted.push(format!("{}: {why}", shown.display())),
            }
        }
    }
    l
}
