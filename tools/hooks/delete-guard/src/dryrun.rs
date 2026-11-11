//! The dry run of each delete action: the exact list of what it deletes,
//! computed from the file system and from read-only runs of the programs
//! involved. Nothing here changes anything.

use crate::model::{DockerKind, Item, Listing, Op, XargsSpec};
use crate::runner::Runner;
use crate::sql::{self, SqliteDelete};
use crate::words;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// A recursive listing stops here; the rest is reported as not listed.
pub const MAX_ENTRIES: usize = 100_000;

pub fn list(op: &Op, runner: &dyn Runner) -> Listing {
    match op {
        Op::Rm {
            paths,
            recursive,
            empty_dirs,
        } => rm(paths, *recursive, *empty_dirs),
        Op::Rmdir { paths, parents, .. } => rmdir(paths, *parents),
        Op::Unlink { path } => unlink(path),
        Op::Find {
            program,
            cwd,
            dry_args,
            recursive,
        } => find(program, cwd, dry_args, *recursive, runner),
        Op::Xargs {
            cwd,
            producers,
            stdin,
            xargs,
        } => xargs_list(cwd, producers, stdin.as_deref(), xargs, runner),
        Op::GitClean {
            program,
            cwd,
            global,
            dry_args,
        } => git_clean(program, cwd, global, dry_args, runner),
        Op::GitResetHard {
            program,
            cwd,
            global,
            target,
        } => git_reset(program, cwd, global, target, runner),
        Op::GitBranchDelete {
            program,
            cwd,
            global,
            names,
            remote,
        } => git_branch(program, cwd, global, names, *remote, runner),
        Op::GitPush {
            remote,
            refspecs,
            flags,
            ..
        } => Listing::items(vec![Item::external(
            format!(
                "git push {} {} ({})",
                remote,
                refspecs.join(" "),
                flags.join(" ")
            )
            .replace("  ", " "),
            "the target is a remote repository",
        )]),
        Op::Docker {
            program,
            cwd,
            global,
            kind,
        } => docker(program, cwd, global, kind, runner),
        Op::Rsync {
            program,
            cwd,
            args,
            dest,
        } => rsync(program, cwd, args, dest, runner),
        Op::RsyncUnlisted { args, why, .. } => Listing {
            items: vec![Item::external(format!("rsync {}", args.join(" ")), why)],
            unlisted: vec![format!("rsync: {why}")],
        },
        Op::Truncate { paths, how } => truncate(paths, how),
        Op::Sqlite {
            program,
            cwd,
            db,
            statements,
        } => sqlite(program, cwd, db, statements, runner),
        Op::ServerSql {
            client, statements, ..
        } => Listing {
            items: statements
                .iter()
                .map(|s| {
                    Item::external(
                        format!("{client}: {s}"),
                        "the rows are on a database server",
                    )
                })
                .collect(),
            unlisted: vec![format!(
                "{client}: the dry run does not connect to a database server to list rows"
            )],
        },
    }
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
fn walk_tree(root: &Path, out: &mut Listing) {
    let mut stack = vec![root.to_path_buf()];
    let mut count = 0usize;
    while let Some(p) = stack.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        count += 1;
        if count > MAX_ENTRIES {
            out.unlisted.push(format!(
                "{}: more than {MAX_ENTRIES} entries; the listing stopped",
                root.display()
            ));
            return;
        }
        let kind = kind_of(&meta);
        out.items.push(Item::path(kind, words::check_path(&p)));
        if kind == "dir" {
            match std::fs::read_dir(&p) {
                Ok(rd) => {
                    let mut children: Vec<PathBuf> =
                        rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
                    children.sort();
                    stack.extend(children.into_iter().rev());
                }
                Err(e) => out
                    .unlisted
                    .push(format!("{}: cannot be read ({e})", p.display())),
            }
        }
    }
}

fn rm(paths: &[PathBuf], recursive: bool, empty_dirs: bool) -> Listing {
    let mut out = Listing::default();
    for p in paths {
        match std::fs::symlink_metadata(p) {
            Err(_) => out.items.push(Item::path("absent", words::check_path(p))),
            Ok(meta) if meta.is_dir() => {
                if recursive {
                    walk_tree(p, &mut out);
                } else if empty_dirs && is_empty_dir(p) {
                    out.items.push(Item::path("dir", words::check_path(p)));
                }
                // A folder without -r (or not empty with -d): rm refuses it.
            }
            Ok(meta) => out
                .items
                .push(Item::path(kind_of(&meta), words::check_path(p))),
        }
    }
    out
}

fn is_empty_dir(p: &Path) -> bool {
    std::fs::read_dir(p)
        .map(|mut rd| rd.next().is_none())
        .unwrap_or(false)
}

fn rmdir(paths: &[(String, PathBuf)], parents: bool) -> Listing {
    let mut out = Listing::default();
    let mut removed: BTreeSet<PathBuf> = BTreeSet::new();
    for (written, abs) in paths {
        let mut cur_written = PathBuf::from(written);
        let mut cur = abs.clone();
        loop {
            let empty = std::fs::read_dir(&cur)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .all(|e| removed.contains(&e.path()))
                })
                .unwrap_or(false);
            if !std::fs::symlink_metadata(&cur)
                .map(|m| m.is_dir())
                .unwrap_or(false)
            {
                if !cur.exists() && removed.is_empty() {
                    out.items
                        .push(Item::path("absent", words::check_path(&cur)));
                }
                break;
            }
            if !empty {
                break;
            }
            out.items.push(Item::path("dir", words::check_path(&cur)));
            removed.insert(cur.clone());
            if !parents {
                break;
            }
            match cur_written.parent() {
                Some(p)
                    if !p.as_os_str().is_empty() && p != Path::new("/") && p != Path::new(".") =>
                {
                    cur_written = p.to_path_buf();
                    cur = cur.parent().map(Path::to_path_buf).unwrap_or_default();
                }
                _ => break,
            }
        }
    }
    out
}

fn unlink(p: &Path) -> Listing {
    match std::fs::symlink_metadata(p) {
        Err(_) => Listing::items(vec![Item::path("absent", words::check_path(p))]),
        Ok(m) if m.is_dir() => Listing::default(),
        Ok(m) => Listing::items(vec![Item::path(kind_of(&m), words::check_path(p))]),
    }
}

fn truncate(paths: &[PathBuf], how: &str) -> Listing {
    let mut out = Listing::default();
    for p in paths {
        // Only an existing regular file with content loses anything.
        if let Ok(m) = std::fs::metadata(p) {
            if m.is_file() && m.len() > 0 {
                out.items.push(Item {
                    line: format!("truncate {} ({how})", words::check_path(p).display()),
                    paths: vec![words::check_path(p)],
                    external: None,
                    location: None,
                });
            }
        }
    }
    out
}

fn find(
    program: &str,
    cwd: &Path,
    args: &[String],
    recursive: bool,
    runner: &dyn Runner,
) -> Listing {
    let out = match runner.run(program, args, cwd, None) {
        Ok(o) => o,
        Err(e) => return Listing::unlisted(format!("find dry run: {e}")),
    };
    if !out.ok() {
        return Listing::unlisted(format!(
            "find dry run exited with status {:?}: {}",
            out.status,
            out.stderr.trim()
        ));
    }
    let mut listing = Listing::default();
    for raw in out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let p = words::absolute(cwd, &String::from_utf8_lossy(raw));
        if recursive {
            walk_tree(&p, &mut listing);
        } else if let Ok(m) = std::fs::symlink_metadata(&p) {
            listing
                .items
                .push(Item::path(kind_of(&m), words::check_path(&p)));
        }
    }
    listing
}

/// Split xargs input the way xargs does.
pub fn xargs_split(input: &[u8], spec: &XargsSpec) -> Result<Vec<String>, String> {
    let text = String::from_utf8_lossy(input).into_owned();
    let mut items: Vec<String> = if spec.null {
        text.split('\0')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    } else if let Some(d) = spec.delimiter {
        text.split(d)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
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
                            Some('\n') | None => {
                                return Err("xargs input has an unmatched quote".into())
                            }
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

fn xargs_list(
    cwd: &Path,
    producers: &[Vec<String>],
    stdin: Option<&[u8]>,
    spec: &XargsSpec,
    runner: &dyn Runner,
) -> Listing {
    let mut data: Option<Vec<u8>> = stdin.map(<[u8]>::to_vec);
    for argv in producers {
        match runner.run(&argv[0], &argv[1..], cwd, data.as_deref()) {
            Ok(o) => data = Some(o.stdout),
            Err(e) => {
                return Listing::unlisted(format!(
                    "running `{}` to list the xargs input: {e}",
                    argv.join(" ")
                ))
            }
        }
    }
    let items = match xargs_split(data.as_deref().unwrap_or_default(), spec) {
        Ok(i) => i,
        Err(e) => return Listing::unlisted(e),
    };
    // The command lines xargs builds.
    let mut lines: Vec<Vec<String>> = Vec::new();
    if let Some(r) = &spec.replace {
        for it in &items {
            lines.push(
                spec.command
                    .iter()
                    .map(|a| a.replace(r.as_str(), it))
                    .collect(),
            );
        }
    } else if !items.is_empty() {
        lines.push(
            spec.command
                .iter()
                .cloned()
                .chain(items.iter().cloned())
                .collect(),
        );
    }
    let mut out = Listing::default();
    for line in lines {
        let name = line[0]
            .rsplit('/')
            .next()
            .unwrap_or(&line[0])
            .trim_start_matches('g')
            .to_string();
        let mut opts_done = false;
        let (mut recursive, mut empty_dirs, mut parents) = (false, false, false);
        let mut operands = Vec::new();
        for a in &line[1..] {
            if !opts_done && a == "--" {
                opts_done = true;
            } else if !opts_done && a.starts_with('-') && a.len() > 1 {
                recursive |= a == "--recursive"
                    || (!a.starts_with("--") && (a.contains('r') || a.contains('R')));
                empty_dirs |= a == "--dir" || (!a.starts_with("--") && a.contains('d'));
                parents |= a == "--parents" || (!a.starts_with("--") && a.contains('p'));
            } else {
                operands.push(a.clone());
            }
        }
        let abs: Vec<PathBuf> = operands.iter().map(|o| words::absolute(cwd, o)).collect();
        let part = match name.as_str() {
            "rm" => rm(&abs, recursive, empty_dirs),
            "rmdir" => rmdir(
                &operands
                    .iter()
                    .cloned()
                    .zip(abs.iter().cloned())
                    .collect::<Vec<_>>(),
                parents,
            ),
            _ => {
                let mut l = Listing::default();
                for p in &abs {
                    l.items.extend(unlink(p).items);
                }
                l
            }
        };
        out.items.extend(part.items);
        out.unlisted.extend(part.unlisted);
    }
    out
}

fn git_args(global: &[String], rest: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = vec![
        "-c".into(),
        "core.fsmonitor=false".into(),
        "-c".into(),
        "core.quotePath=false".into(),
    ];
    v.extend(global.iter().cloned());
    v.extend(rest.iter().map(|s| s.to_string()));
    v
}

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

fn git_clean(
    program: &str,
    cwd: &Path,
    global: &[String],
    dry: &[String],
    runner: &dyn Runner,
) -> Listing {
    let args = git_args(global, &dry.iter().map(String::as_str).collect::<Vec<_>>());
    let out = match runner.run(program, &args, cwd, None) {
        Ok(o) if o.ok() => o,
        Ok(o) => {
            return Listing::unlisted(format!(
                "git clean -n exited with status {:?}: {}",
                o.status,
                o.stderr.trim()
            ))
        }
        Err(e) => return Listing::unlisted(format!("git clean -n: {e}")),
    };
    let mut listing = Listing::default();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some(rest) = line.strip_prefix("Would remove ") else {
            continue;
        };
        let p = words::absolute(cwd, &git_unquote(rest));
        walk_tree(&p, &mut listing);
    }
    listing
}

fn git_reset(
    program: &str,
    cwd: &Path,
    global: &[String],
    target: &str,
    runner: &dyn Runner,
) -> Listing {
    let mut listing = Listing::default();
    let run = |rest: &[&str]| -> Result<Vec<u8>, String> {
        match runner.run(program, &git_args(global, rest), cwd, None) {
            Ok(o) if o.ok() => Ok(o.stdout),
            Ok(o) => Err(format!(
                "git {} exited with status {:?}: {}",
                rest.join(" "),
                o.status,
                o.stderr.trim()
            )),
            Err(e) => Err(e),
        }
    };
    let top = match run(&["rev-parse", "--show-toplevel"]) {
        Ok(t) => PathBuf::from(String::from_utf8_lossy(&t).trim()),
        Err(e) => return Listing::unlisted(e),
    };
    let target_commit = match run(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("{target}^{{commit}}"),
    ]) {
        Ok(t) => String::from_utf8_lossy(&t).trim().to_string(),
        Err(e) => {
            return Listing::unlisted(format!(
                "git reset --hard {target}: the target is not a commit ({e})"
            ))
        }
    };
    // Uncommitted changes to tracked files (staged or not) are lost.
    match run(&[
        "diff",
        "--name-only",
        "-z",
        "--no-ext-diff",
        "--no-textconv",
        &target_commit,
    ]) {
        Ok(out) => {
            for name in out.split(|b| *b == 0).filter(|s| !s.is_empty()) {
                let p = top.join(String::from_utf8_lossy(name).as_ref());
                listing.items.push(Item {
                    line: format!("reset {}", words::check_path(&p).display()),
                    paths: vec![words::check_path(&p)],
                    external: None,
                    location: None,
                });
            }
        }
        Err(e) => listing.unlisted.push(e),
    }
    // Untracked files that the target's tree overwrites.
    if let (Ok(tree), Ok(tracked)) = (
        run(&["ls-tree", "-r", "-z", "--name-only", &target_commit]),
        run(&["ls-files", "-z"]),
    ) {
        let tracked: BTreeSet<&[u8]> = tracked.split(|b| *b == 0).collect();
        for name in tree.split(|b| *b == 0).filter(|s| !s.is_empty()) {
            if tracked.contains(name) {
                continue;
            }
            let p = top.join(String::from_utf8_lossy(name).as_ref());
            if std::fs::symlink_metadata(&p).is_ok() {
                listing.items.push(Item {
                    line: format!("overwrite untracked {}", words::check_path(&p).display()),
                    paths: vec![words::check_path(&p)],
                    external: None,
                    location: None,
                });
            }
        }
    }
    // Commits that leave the branch (the reflog keeps them for a while).
    match run(&["rev-list", &format!("{target_commit}..HEAD")]) {
        Ok(out) => {
            for sha in String::from_utf8_lossy(&out).lines() {
                listing.items.push(Item::in_folder(
                    format!("commit {sha} leaves the current branch"),
                    cwd,
                ));
            }
        }
        Err(e) => listing.unlisted.push(e),
    }
    listing
}

fn git_branch(
    program: &str,
    cwd: &Path,
    global: &[String],
    names: &[String],
    remote: bool,
    runner: &dyn Runner,
) -> Listing {
    let mut listing = Listing::default();
    for n in names {
        let r = if remote {
            format!("refs/remotes/{n}")
        } else {
            format!("refs/heads/{n}")
        };
        match runner.run(
            program,
            &git_args(global, &["rev-parse", "--verify", "--quiet", &r]),
            cwd,
            None,
        ) {
            Ok(o) if o.ok() => {
                let sha = String::from_utf8_lossy(&o.stdout).trim().to_string();
                listing
                    .items
                    .push(Item::in_folder(format!("branch {n} at {sha}"), cwd));
            }
            Ok(_) => listing
                .items
                .push(Item::in_folder(format!("absent branch {n}"), cwd)),
            Err(e) => listing.unlisted.push(format!("git rev-parse {r}: {e}")),
        }
    }
    listing
}

fn docker(
    program: &str,
    cwd: &Path,
    global: &[String],
    kind: &DockerKind,
    runner: &dyn Runner,
) -> Listing {
    let run = |rest: &[&str]| -> Result<String, String> {
        let mut args = global.to_vec();
        args.extend(rest.iter().map(|s| s.to_string()));
        match runner.run(program, &args, cwd, None) {
            Ok(o) if o.ok() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
            Ok(o) => Err(format!(
                "docker {} exited with status {:?}: {}",
                rest.join(" "),
                o.status,
                o.stderr.trim()
            )),
            Err(e) => Err(e),
        }
    };
    let mut l = Listing::default();
    let volume = |name: &str| {
        Item::external(
            format!("volume {name}"),
            "docker volume data is outside the allowed folders",
        )
    };
    match kind {
        DockerKind::Containers { names, volumes } => {
            for n in names {
                match run(&["container", "inspect", "--format", "{{.Id}} {{.Name}}", n]) {
                    Ok(s) => {
                        let s = s.trim();
                        let (id, name) = s.split_once(' ').unwrap_or((s, n));
                        l.items.push(Item::other(format!(
                            "container {} {}",
                            name.trim_start_matches('/'),
                            &id[..id.len().min(12)]
                        )));
                        if *volumes {
                            match run(&[
                                "container",
                                "inspect",
                                "--format",
                                "{{range .Mounts}}{{if eq .Type \"volume\"}}{{.Name}} {{end}}{{end}}",
                                n,
                            ]) {
                                Ok(v) => {
                                    for vol in v.split_whitespace() {
                                        // -v removes anonymous volumes only.
                                        if vol.len() == 64 && vol.chars().all(|c| c.is_ascii_hexdigit()) {
                                            l.items.push(volume(vol));
                                        }
                                    }
                                }
                                Err(e) => l.unlisted.push(e),
                            }
                        }
                    }
                    Err(_) => l.items.push(Item::other(format!("absent container {n}"))),
                }
            }
        }
        DockerKind::Images { names } => {
            for n in names {
                match run(&["image", "inspect", "--format", "{{.Id}}", n]) {
                    Ok(s) => l.items.push(Item::other(format!("image {n} {}", s.trim()))),
                    Err(_) => l.items.push(Item::other(format!("absent image {n}"))),
                }
            }
        }
        DockerKind::Volumes { names } => {
            for n in names {
                match run(&["volume", "inspect", "--format", "{{.Name}}", n]) {
                    Ok(_) => l.items.push(volume(n)),
                    Err(_) => l.items.push(Item::other(format!("absent volume {n}"))),
                }
            }
        }
        DockerKind::Prune { what, args } => {
            let all = args.iter().any(|a| a == "-a" || a == "--all");
            let filters: Vec<String> = args
                .windows(2)
                .filter(|w| w[0] == "--filter")
                .map(|w| w[1].clone())
                .chain(
                    args.iter()
                        .filter_map(|a| a.strip_prefix("--filter=").map(String::from)),
                )
                .collect();
            if filters.iter().any(|f| f.starts_with("until")) {
                l.unlisted.push(format!(
                    "docker {what} prune --filter until=…: the list command has no such filter"
                ));
                return l;
            }
            let mut extra: Vec<String> = Vec::new();
            for f in &filters {
                extra.push("--filter".into());
                extra.push(f.clone());
            }
            let with = |base: &[&str]| -> Vec<String> {
                base.iter()
                    .map(|s| s.to_string())
                    .chain(extra.iter().cloned())
                    .collect()
            };
            let containers = |l: &mut Listing| {
                let a = with(&[
                    "container",
                    "ls",
                    "-a",
                    "--no-trunc",
                    "--format",
                    "{{.ID}} {{.Names}}",
                    "--filter",
                    "status=exited",
                    "--filter",
                    "status=created",
                    "--filter",
                    "status=dead",
                ]);
                match run(&a.iter().map(String::as_str).collect::<Vec<_>>()) {
                    Ok(s) => l.items.extend(s.lines().filter(|x| !x.is_empty()).map(|x| {
                        let (id, name) = x.split_once(' ').unwrap_or((x, ""));
                        Item::other(format!("container {name} {}", &id[..id.len().min(12)]))
                    })),
                    Err(e) => l.unlisted.push(e),
                }
            };
            let images = |l: &mut Listing| {
                if all {
                    l.unlisted.push("docker image prune -a: the images no container uses are not listed by a docker list command".into());
                    return;
                }
                let a = with(&[
                    "image",
                    "ls",
                    "-q",
                    "--no-trunc",
                    "--filter",
                    "dangling=true",
                ]);
                match run(&a.iter().map(String::as_str).collect::<Vec<_>>()) {
                    Ok(s) => l.items.extend(
                        s.lines()
                            .filter(|x| !x.is_empty())
                            .map(|x| Item::other(format!("image {x}"))),
                    ),
                    Err(e) => l.unlisted.push(e),
                }
            };
            let networks = |l: &mut Listing| {
                let a = with(&[
                    "network",
                    "ls",
                    "--format",
                    "{{.Name}}",
                    "--filter",
                    "dangling=true",
                ]);
                match run(&a.iter().map(String::as_str).collect::<Vec<_>>()) {
                    Ok(s) => l.items.extend(
                        s.lines()
                            .filter(|x| !x.is_empty() && !matches!(*x, "bridge" | "host" | "none"))
                            .map(|x| Item::other(format!("network {x}"))),
                    ),
                    Err(e) => l.unlisted.push(e),
                }
            };
            let volumes = |l: &mut Listing| {
                let a = with(&["volume", "ls", "-q", "--filter", "dangling=true"]);
                match run(&a.iter().map(String::as_str).collect::<Vec<_>>()) {
                    Ok(s) => l
                        .items
                        .extend(s.lines().filter(|x| !x.is_empty()).map(volume)),
                    Err(e) => l.unlisted.push(e),
                }
            };
            match what.as_str() {
                "container" => containers(&mut l),
                "image" => images(&mut l),
                "network" => networks(&mut l),
                "volume" => volumes(&mut l),
                "system" => {
                    containers(&mut l);
                    networks(&mut l);
                    images(&mut l);
                    if args.iter().any(|a| a == "--volumes") {
                        volumes(&mut l);
                    }
                    l.unlisted.push("docker system prune also removes build cache, which no docker list command lists".into());
                }
                _ => l.unlisted.push(format!(
                    "docker {what} prune removes build cache, which no docker list command lists"
                )),
            }
        }
    }
    l
}

fn rsync(program: &str, cwd: &Path, args: &[String], dest: &Path, runner: &dyn Runner) -> Listing {
    let out = match runner.run(program, args, cwd, None) {
        Ok(o) if o.ok() => o,
        Ok(o) => {
            return Listing::unlisted(format!(
                "rsync --dry-run exited with status {:?}: {}",
                o.status,
                o.stderr.trim()
            ))
        }
        Err(e) => return Listing::unlisted(format!("rsync --dry-run: {e}")),
    };
    let mut l = Listing::default();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some(rest) = line.strip_prefix("*deleting") else {
            continue;
        };
        let name = rest.trim_start();
        let p = dest.join(name.trim_end_matches('/'));
        let kind = if name.ends_with('/') { "dir" } else { "file" };
        l.items.push(Item::path(kind, words::check_path(&p)));
    }
    l
}

fn sqlite(
    program: &str,
    cwd: &Path,
    db: &Path,
    statements: &[String],
    runner: &dyn Runner,
) -> Listing {
    let mut l = Listing::default();
    if !db.exists() {
        return l; // a new empty database: nothing to delete
    }
    let dbs = db.to_string_lossy().into_owned();
    let shown = words::check_path(db);
    let query = |q: &str| -> Result<String, String> {
        let args: Vec<String> = ["-readonly", "-batch", "-noheader", "-safe", &dbs, q]
            .iter()
            .map(|s| s.to_string())
            .collect();
        match runner.run(program, &args, cwd, None) {
            Ok(o) if o.ok() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
            Ok(o) => Err(format!(
                "sqlite3 {q:?} exited with status {:?}: {}",
                o.status,
                o.stderr.trim()
            )),
            Err(e) => Err(e),
        }
    };
    let quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
    for text in statements {
        let Ok(parsed) = sql::statements(text) else {
            l.unlisted.push(format!("SQL cannot be read: {text}"));
            continue;
        };
        for st in parsed {
            match sql::sqlite_delete(&st) {
                SqliteDelete::Rows { table, select } => {
                    let bare = table
                        .rsplit('.')
                        .next()
                        .unwrap_or(&table)
                        .trim_matches(|c| c == '"' || c == '`' || c == '[' || c == ']');
                    // Triggers and ON DELETE actions delete or change more rows.
                    let side = format!(
                        "SELECT (SELECT count(*) FROM sqlite_master WHERE type='trigger' AND tbl_name={t}) + \
                         (SELECT count(*) FROM sqlite_master m, pragma_foreign_key_list(m.name) f \
                          WHERE f.\"table\"={t} AND f.on_delete IN ('CASCADE','SET NULL','SET DEFAULT'))",
                        t = quote(bare)
                    );
                    match query(&side) {
                        Ok(n) if n.trim() == "0" => {}
                        Ok(_) => l.unlisted.push(format!(
                            "{}: table {table} has triggers or ON DELETE actions",
                            shown.display()
                        )),
                        Err(e) => l.unlisted.push(e),
                    }
                    match query(&select) {
                        Ok(rows) => {
                            for r in rows.lines().filter(|r| !r.is_empty()) {
                                l.items.push(Item {
                                    line: format!("row {} {table} rowid={r}", shown.display()),
                                    paths: vec![shown.clone()],
                                    external: None,
                                    location: None,
                                });
                            }
                        }
                        Err(e) => l.unlisted.push(e),
                    }
                }
                SqliteDelete::Drop {
                    kind,
                    name,
                    if_exists,
                } => {
                    let bare = name
                        .rsplit('.')
                        .next()
                        .unwrap_or(&name)
                        .trim_matches(|c| c == '"' || c == '`' || c == '[' || c == ']');
                    let exists = query(&format!(
                        "SELECT count(*) FROM sqlite_master WHERE type={} AND name={}",
                        quote(&kind.to_ascii_lowercase()),
                        quote(bare)
                    ));
                    match exists {
                        Ok(n) if n.trim() == "0" => {
                            if !if_exists {
                                l.items.push(Item {
                                    line: format!(
                                        "absent {} {} {name}",
                                        kind.to_ascii_lowercase(),
                                        shown.display()
                                    ),
                                    paths: vec![shown.clone()],
                                    external: None,
                                    location: None,
                                });
                            }
                        }
                        Ok(_) => {
                            let detail = if kind == "TABLE" {
                                match query(&format!("SELECT count(*) FROM {name}")) {
                                    Ok(n) => format!(" ({} rows)", n.trim()),
                                    Err(e) => {
                                        l.unlisted.push(e);
                                        String::new()
                                    }
                                }
                            } else {
                                String::new()
                            };
                            l.items.push(Item {
                                line: format!(
                                    "{} {} {name}{detail}",
                                    kind.to_ascii_lowercase(),
                                    shown.display()
                                ),
                                paths: vec![shown.clone()],
                                external: None,
                                location: None,
                            });
                        }
                        Err(e) => l.unlisted.push(e),
                    }
                }
                SqliteDelete::Unlisted(why) => {
                    l.unlisted.push(format!("{}: {why}", shown.display()))
                }
            }
        }
    }
    l
}
