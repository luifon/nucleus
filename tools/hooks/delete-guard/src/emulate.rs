//! The guard's own versions of the read-only programs that produce input for
//! `xargs rm` or for a shell or SQL client (review findings H3 and H8).
//!
//! The guard never runs these programs. It computes their output itself, for
//! the options listed here only; any other option or program is refused with
//! a request to write the names in the command or in a file. Programs whose
//! output order depends on the locale or on the file system (`sort`, `ls`,
//! `find`, `grep -r`) mark the output unordered, and `head`/`tail` after them
//! are refused, because the guard would pick different lines.

use crate::{find, fsx, gitro, walk};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct Output {
    pub bytes: Vec<u8>,
    /// The line order is the order the real program produces.
    pub ordered: bool,
}

type R<T> = Result<T, String>;

fn refuse<T>(argv: &[String], why: &str) -> R<T> {
    Err(format!("`{}`: {why}", argv.join(" ")))
}

/// Compute the output of a pipeline of read-only stages.
pub fn pipeline(stages: &[Vec<String>], cwd: &Path, input: Option<Output>) -> R<Output> {
    let mut data = input;
    for argv in stages {
        data = Some(stage(argv, cwd, data)?);
    }
    Ok(data.unwrap_or(Output {
        bytes: vec![],
        ordered: true,
    }))
}

fn input_or_files(argv: &[String], files: &[String], cwd: &Path, input: Option<Output>) -> R<Output> {
    if files.is_empty() || files == ["-"] {
        return input.ok_or_else(|| {
            format!("`{}` reads the caller's input, which the guard cannot see", argv.join(" "))
        });
    }
    let mut bytes = Vec::new();
    for f in files {
        bytes.extend(fsx::read_regular(&fsx::lexical(cwd, f))?);
    }
    Ok(Output {
        bytes,
        ordered: true,
    })
}

fn lines(b: &[u8]) -> Vec<&[u8]> {
    let mut v: Vec<&[u8]> = b.split(|c| *c == b'\n').collect();
    if v.last().is_some_and(|l| l.is_empty()) {
        v.pop();
    }
    v
}

fn join_lines(v: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for l in v {
        out.extend_from_slice(l);
        out.push(b'\n');
    }
    out
}

fn stage(argv: &[String], cwd: &Path, input: Option<Output>) -> R<Output> {
    let Some(name) = argv.first() else {
        return refuse(argv, "an empty command");
    };
    let args = &argv[1..];
    match walk::program_name(name).as_str() {
        "echo" => echo(argv, args),
        "printf" => printf(argv, args),
        "cat" => {
            if args.iter().any(|a| a.starts_with('-') && a != "-") {
                return refuse(argv, "cat options are not read by the guard");
            }
            input_or_files(argv, args, cwd, input)
        }
        "find" => {
            let flavor = find::Flavor::for_program(name.rsplit('/').next() == Some("gfind"));
            let spec = find::parse(args, flavor, cwd).map_err(|e| format!("`{}`: {e}", argv.join(" ")))?;
            if spec.has_delete || !spec.execs.is_empty() {
                return refuse(argv, "find with an action other than printing");
            }
            let hits = spec.run_in(cwd);
            if let Some(u) = hits.unlisted.first() {
                return Err(u.clone());
            }
            let sep = if spec.print0 { 0u8 } else { b'\n' };
            let mut bytes = Vec::new();
            for p in hits.printed {
                bytes.extend_from_slice(p.as_bytes());
                bytes.push(sep);
            }
            Ok(Output {
                bytes,
                ordered: false,
            })
        }
        "ls" => ls(argv, args, cwd),
        "sort" => {
            let mut unique = false;
            let mut reverse = false;
            let mut files = Vec::new();
            for a in args {
                match a.as_str() {
                    "-u" | "--unique" => unique = true,
                    "-r" | "--reverse" => reverse = true,
                    "-ur" | "-ru" => {
                        unique = true;
                        reverse = true
                    }
                    _ if a.starts_with('-') && a != "-" => {
                        return refuse(argv, "only sort -u and -r are read by the guard")
                    }
                    _ => files.push(a.clone()),
                }
            }
            let inp = input_or_files(argv, &files, cwd, input)?;
            let mut v = lines(&inp.bytes);
            v.sort();
            if unique {
                v.dedup();
            }
            if reverse {
                v.reverse();
            }
            Ok(Output {
                bytes: join_lines(&v),
                ordered: false,
            })
        }
        "uniq" => {
            if args.iter().any(|a| a.starts_with('-') && a != "-") {
                return refuse(argv, "uniq options are not read by the guard");
            }
            if args.len() > 1 {
                return refuse(argv, "uniq with a second operand writes a file");
            }
            let inp = input_or_files(argv, args, cwd, input)?;
            let mut v = lines(&inp.bytes);
            v.dedup();
            Ok(Output {
                bytes: join_lines(&v),
                ordered: inp.ordered,
            })
        }
        "head" | "tail" => {
            let tail = name.ends_with("tail");
            let (n, files) = head_args(argv, args)?;
            let inp = input_or_files(argv, &files, cwd, input)?;
            if !inp.ordered {
                return refuse(
                    argv,
                    "its input order depends on the locale or the file system, so the guard cannot tell which lines it keeps",
                );
            }
            let v = lines(&inp.bytes);
            let kept: Vec<&[u8]> = if tail {
                v[v.len().saturating_sub(n)..].to_vec()
            } else {
                v.into_iter().take(n).collect()
            };
            Ok(Output {
                bytes: join_lines(&kept),
                ordered: true,
            })
        }
        "grep" | "egrep" | "fgrep" => grep(argv, cwd, input),
        "git" => git_ls_files(argv, args, cwd),
        _ => refuse(
            argv,
            "the guard computes the output of echo, printf, cat, find, ls, sort, uniq, grep, head, tail and git ls-files only; write the names in the command, or in a file read with `xargs -a FILE`",
        ),
    }
}

fn echo(argv: &[String], args: &[String]) -> R<Output> {
    let mut newline = true;
    let mut i = 0;
    while let Some(a) = args.get(i) {
        if a == "-n" {
            newline = false;
            i += 1;
        } else if a.starts_with('-') && a.len() > 1 && a[1..].chars().all(|c| "neE".contains(c)) {
            return refuse(argv, "echo -e and -E differ between bash and zsh");
        } else {
            break;
        }
    }
    let text = args[i..].join(" ");
    if text.contains('\\') {
        return refuse(argv, "zsh's echo reads backslash escapes and bash's does not; use printf");
    }
    let mut bytes = text.into_bytes();
    if newline {
        bytes.push(b'\n');
    }
    Ok(Output {
        bytes,
        ordered: true,
    })
}

fn printf(argv: &[String], args: &[String]) -> R<Output> {
    let Some(fmt) = args.first() else {
        return refuse(argv, "printf without a format");
    };
    let mut rest: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    let mut out = Vec::new();
    loop {
        let mut used = 0;
        let mut chars = fmt.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some('n') => out.push(b'\n'),
                    Some('t') => out.push(b'\t'),
                    Some('\\') => out.push(b'\\'),
                    Some('0') if chars.peek().is_none_or(|n| !n.is_ascii_digit()) => out.push(0),
                    _ => return refuse(argv, "printf escapes other than \\n \\t \\\\ \\0"),
                },
                '%' => match chars.next() {
                    Some('%') => out.push(b'%'),
                    Some('s') => {
                        let v = rest.get(used).copied().unwrap_or("");
                        out.extend_from_slice(v.as_bytes());
                        used += 1;
                    }
                    _ => return refuse(argv, "printf conversions other than %s and %%"),
                },
                o => {
                    let mut b = [0u8; 4];
                    out.extend_from_slice(o.encode_utf8(&mut b).as_bytes());
                }
            }
        }
        if used == 0 || used >= rest.len() {
            break;
        }
        rest.drain(..used);
    }
    Ok(Output {
        bytes: out,
        ordered: true,
    })
}

fn ls(argv: &[String], args: &[String], cwd: &Path) -> R<Output> {
    let (mut all, mut almost) = (false, false);
    let mut operands = Vec::new();
    for a in args {
        if a.starts_with('-') && a.len() > 1 {
            for c in a[1..].chars() {
                match c {
                    '1' => {}
                    'a' => all = true,
                    'A' => almost = true,
                    _ => return refuse(argv, "ls options other than -1, -a and -A"),
                }
            }
        } else {
            operands.push(a.clone());
        }
    }
    if operands.len() > 1 {
        return refuse(argv, "ls with several operands prints headers");
    }
    let target = operands.first().cloned().unwrap_or_else(|| ".".into());
    let p = fsx::lexical(cwd, &target);
    let meta = std::fs::metadata(&p).map_err(|e| format!("ls {target}: {e}"))?;
    let mut names: Vec<String> = Vec::new();
    if meta.is_dir() {
        if all {
            names.push(".".into());
            names.push("..".into());
        }
        for e in std::fs::read_dir(&p).map_err(|e| format!("ls {target}: {e}"))?.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with('.') && !(all || almost) {
                continue;
            }
            names.push(n);
        }
    } else {
        names.push(target);
    }
    names.sort();
    let mut bytes = Vec::new();
    for n in names {
        bytes.extend_from_slice(n.as_bytes());
        bytes.push(b'\n');
    }
    Ok(Output {
        bytes,
        ordered: false,
    })
}

fn head_args(argv: &[String], args: &[String]) -> R<(usize, Vec<String>)> {
    let mut n = 10usize;
    let mut files = Vec::new();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        if a == "-n" {
            let v = args.get(i + 1).ok_or("head -n without a number")?;
            n = v.parse().map_err(|_| format!("`{}`: the count {v}", argv.join(" ")))?;
            i += 2;
            continue;
        }
        if let Some(v) = a.strip_prefix("-n").or_else(|| a.strip_prefix('-')) {
            if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) {
                n = v.parse().unwrap_or(10);
                i += 1;
                continue;
            }
            if a != "-" {
                return refuse(argv, "head and tail options other than -n N");
            }
        }
        files.push(a.clone());
        i += 1;
    }
    Ok((n, files))
}

/// A basic or extended regular expression translated to the regex crate,
/// for the forms both read the same way.
fn translate(pat: &str, extended: bool) -> R<String> {
    let mut out = String::new();
    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                let Some(&n) = chars.get(i + 1) else {
                    return Err("a pattern that ends with a backslash".into());
                };
                if n.is_ascii_alphanumeric() || (!extended && "(){}|+?<>".contains(n)) {
                    return Err(format!("the pattern escape \\{n}"));
                }
                out.push('\\');
                out.push(n);
                i += 2;
                continue;
            }
            '[' => {
                // Copy the bracket expression; `[^` / `[!` are not the same.
                let mut j = i + 1;
                if chars.get(j) == Some(&'^') {
                    j += 1;
                }
                if chars.get(j) == Some(&']') {
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    if chars[j] == '[' || chars[j] == '\\' {
                        return Err("a bracket expression with [ or \\ inside".into());
                    }
                    j += 1;
                }
                if j >= chars.len() {
                    return Err("an unclosed bracket expression".into());
                }
                out.extend(chars[i..=j].iter());
                i = j + 1;
                continue;
            }
            '.' | '*' => out.push(c),
            '^' if i == 0 => out.push(c),
            '$' if i + 1 == chars.len() => out.push(c),
            '(' | ')' | '|' | '+' | '?' | '{' | '}' if extended => {
                if c == '{' {
                    return Err("interval expressions".into());
                }
                out.push(c)
            }
            _ => out.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    Ok(out)
}

fn grep(argv: &[String], cwd: &Path, input: Option<Output>) -> R<Output> {
    let name = walk::program_name(&argv[0]);
    let (mut extended, mut fixed) = (name == "egrep", name == "fgrep");
    let (mut invert, mut fold, mut whole, mut list, mut list_not, mut recursive) =
        (false, false, false, false, false, false);
    let (mut no_name, mut with_name, mut skip_binary) = (false, false, false);
    let mut patterns: Vec<String> = Vec::new();
    let mut operands = Vec::new();
    let mut includes: Vec<String> = Vec::new();
    let mut excludes: Vec<String> = Vec::new();
    let mut exclude_dirs: Vec<String> = Vec::new();
    let mut i = 1;
    let mut ended = false;
    while let Some(a) = argv.get(i) {
        i += 1;
        if ended || !a.starts_with('-') || a == "-" {
            operands.push(a.clone());
            continue;
        }
        if a == "--" {
            ended = true;
            continue;
        }
        if let Some(v) = a.strip_prefix("--include=") {
            includes.push(v.into());
            continue;
        }
        if let Some(v) = a.strip_prefix("--exclude=") {
            excludes.push(v.into());
            continue;
        }
        if let Some(v) = a.strip_prefix("--exclude-dir=") {
            exclude_dirs.push(v.into());
            continue;
        }
        if a.starts_with("--") {
            return refuse(argv, &format!("the grep option {a}"));
        }
        let cs: Vec<char> = a[1..].chars().collect();
        let mut k = 0;
        while k < cs.len() {
            match cs[k] {
                'E' => extended = true,
                'F' => fixed = true,
                'G' => extended = false,
                'v' => invert = true,
                'i' => fold = true,
                'x' => whole = true,
                'l' => list = true,
                'L' => list_not = true,
                'r' | 'R' => recursive = true,
                's' | 'q' => {}
                'h' => no_name = true,
                'H' => with_name = true,
                'I' => skip_binary = true,
                'e' => {
                    let rest: String = cs[k + 1..].iter().collect();
                    if rest.is_empty() {
                        let v = argv.get(i).ok_or("grep -e without a pattern")?;
                        patterns.push(v.clone());
                        i += 1;
                    } else {
                        patterns.push(rest);
                    }
                    k = cs.len();
                    continue;
                }
                o => return refuse(argv, &format!("the grep option -{o}")),
            }
            k += 1;
        }
    }
    if patterns.is_empty() {
        if operands.is_empty() {
            return refuse(argv, "grep without a pattern");
        }
        patterns.push(operands.remove(0));
    }
    let mut alts = Vec::new();
    for p in &patterns {
        for one in p.split('\n') {
            let t = if fixed {
                regex::escape(one)
            } else {
                translate(one, extended).map_err(|e| format!("`{}`: {e}", argv.join(" ")))?
            };
            alts.push(if whole { format!("^(?:{t})$") } else { format!("(?:{t})") });
        }
    }
    let re = regex::bytes::RegexBuilder::new(&alts.join("|"))
        .case_insensitive(fold)
        .unicode(false)
        .build()
        .map_err(|e| format!("`{}`: {e}", argv.join(" ")))?;
    let matches_line = |l: &[u8]| re.is_match(l) != invert;
    if operands.is_empty() {
        if recursive {
            return refuse(argv, "grep -r without a path searches a folder that differs between GNU and BSD grep");
        }
        let inp = input.ok_or("grep reads the caller's input, which the guard cannot see")?;
        if list || list_not {
            let any = lines(&inp.bytes).iter().any(|l| matches_line(l));
            let shown = if any != list_not { "(standard input)\n" } else { "" };
            return Ok(Output { bytes: shown.as_bytes().to_vec(), ordered: true });
        }
        let kept: Vec<&[u8]> = lines(&inp.bytes).into_iter().filter(|l| matches_line(l)).collect();
        return Ok(Output { bytes: join_lines(&kept), ordered: inp.ordered });
    }
    // Files, folders with -r.
    let mut files: Vec<String> = Vec::new();
    for op in &operands {
        let p = fsx::lexical(cwd, op);
        if p.is_dir() {
            if !recursive {
                continue;
            }
            collect_files(op, &p, &exclude_dirs, &mut files)?;
        } else {
            files.push(op.clone());
        }
    }
    let filtered: Vec<String> = files
        .into_iter()
        .filter(|f| {
            let base = f.rsplit('/').next().unwrap_or(f);
            (includes.is_empty() || includes.iter().any(|g| crate::glob::matches(g, base)))
                && !excludes.iter().any(|g| crate::glob::matches(g, base))
        })
        .collect();
    let prefix = (recursive || operands.len() > 1 || with_name) && !no_name;
    let mut out = Vec::new();
    for f in &filtered {
        crate::deadline::check()?;
        let data = match fsx::read_regular(&fsx::lexical(cwd, f)) {
            Ok(d) => d,
            Err(e) => return Err(format!("grep: {e}")),
        };
        let binary = data.contains(&0);
        if binary && skip_binary {
            continue;
        }
        let hits: Vec<&[u8]> = lines(&data).into_iter().filter(|l| matches_line(l)).collect();
        if list || list_not {
            if hits.is_empty() == list_not {
                out.extend_from_slice(f.as_bytes());
                out.push(b'\n');
            }
            continue;
        }
        if binary && !hits.is_empty() {
            return refuse(argv, "grep prints a notice instead of the lines of a binary file");
        }
        for h in hits {
            if prefix {
                out.extend_from_slice(f.as_bytes());
                out.push(b':');
            }
            out.extend_from_slice(h);
            out.push(b'\n');
        }
    }
    Ok(Output {
        bytes: out,
        ordered: !recursive,
    })
}

fn collect_files(shown: &str, p: &Path, exclude_dirs: &[String], out: &mut Vec<String>) -> R<()> {
    crate::deadline::check()?;
    if out.len() > find::MAX_ENTRIES {
        return Err("grep -r reads more than 100000 files".into());
    }
    let mut entries: Vec<_> = std::fs::read_dir(p)
        .map_err(|e| format!("grep: {}: {e}", p.display()))?
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let child = if shown.ends_with('/') {
            format!("{shown}{name}")
        } else {
            format!("{shown}/{name}")
        };
        let Ok(m) = std::fs::symlink_metadata(e.path()) else { continue };
        if m.is_dir() {
            if exclude_dirs.iter().any(|g| crate::glob::matches(g, &name)) {
                continue;
            }
            collect_files(&child, &e.path(), exclude_dirs, out)?;
        } else if m.is_file() {
            out.push(child);
        }
    }
    Ok(())
}

fn git_ls_files(argv: &[String], args: &[String], cwd: &Path) -> R<Output> {
    if args.first().map(String::as_str) != Some("ls-files") {
        return refuse(argv, "the guard computes git ls-files only");
    }
    let mut pass: Vec<&str> = vec!["ls-files"];
    let mut i = 1;
    let mut ended = false;
    while let Some(a) = args.get(i) {
        i += 1;
        if ended {
            pass.push(a);
            continue;
        }
        match a.as_str() {
            "--" => {
                ended = true;
                pass.push(a);
            }
            "-z" | "-c" | "--cached" | "-o" | "--others" | "-i" | "--ignored" | "-d"
            | "--deleted" | "--exclude-standard" | "--directory" | "--no-empty-directory"
            | "--full-name" => pass.push(a),
            "-x" | "--exclude" | "-X" | "--exclude-from" => {
                pass.push(a);
                let v = args.get(i).ok_or("git ls-files option without a value")?;
                pass.push(v);
                i += 1;
            }
            _ if a.starts_with("--exclude=") || a.starts_with("--exclude-from=") => pass.push(a),
            _ if a.starts_with('-') => {
                return refuse(argv, &format!("the git ls-files option {a}"));
            }
            _ => pass.push(a),
        }
    }
    let bytes = gitro::run(cwd, &pass)?;
    Ok(Output {
        bytes,
        ordered: true,
    })
}
