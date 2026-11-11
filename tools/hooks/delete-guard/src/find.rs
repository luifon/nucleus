//! The guard's own `find` (review finding H3: the dry run never runs a
//! program the command names).
//!
//! It parses a `find` command line and walks the file system itself. The
//! supported primaries have no side effects; a command with any other
//! primary cannot be listed and goes to the operator. Name tests use the C
//! library's `fnmatch(3)`, the function BSD and GNU find call. Where BSD find
//! (macOS `/usr/bin/find`) and GNU find (`gfind`, Linux) differ (time
//! rounding, the path printed for a start that ends with `/`), the flavor of
//! the program decides.

use crate::deadline;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A walk stops here; the rest is reported as not listed.
pub const MAX_ENTRIES: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Bsd,
    Gnu,
}

impl Flavor {
    /// `find` on macOS is BSD find; `gfind` and any find on Linux are GNU.
    pub fn for_program(gnu_prefixed: bool) -> Flavor {
        if gnu_prefixed || !cfg!(target_os = "macos") {
            Flavor::Gnu
        } else {
            Flavor::Bsd
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cmp {
    Less,
    More,
    Exact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeKind {
    Modified,
    Accessed,
    Changed,
}

/// The delete program of a `-exec` / `-execdir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecDelete {
    pub program: String,
    /// Options and fixed operands, `{}` removed (`{}` must be its own word).
    pub args: Vec<String>,
    /// `-execdir`: fixed operands resolve against the found file's folder.
    pub in_dir: bool,
    /// `+` (one run for many paths) or `;` (one run per path).
    pub batch: bool,
    /// Index of the action, so hits of different actions stay apart.
    pub id: usize,
}

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Const(bool),
    Name { pat: CString, fold: bool, whole_path: bool },
    Type(Vec<char>),
    Empty,
    Newer(SystemTime),
    Time { kind: TimeKind, cmp: Cmp, n: u64, unit: u64 },
    Size { cmp: Cmp, n: u64, unit: u64 },
    Links(Cmp, u64),
    Inum(Cmp, u64),
    Uid(Cmp, u64),
    Gid(Cmp, u64),
    Prune,
    Print,
    Delete,
    Exec(ExecDelete),
    /// An action that only prints (`-ls`, `-printf`): true, prints nothing
    /// the guard uses.
    Quiet,
}

/// A parsed `find` command line.
#[derive(Debug, Clone)]
pub struct Spec {
    pub flavor: Flavor,
    follow_start: bool,
    pub starts: Vec<String>,
    expr: Expr,
    depth_first: bool,
    min_depth: usize,
    max_depth: usize,
    xdev: bool,
    /// The expression has an action; without one find prints every match.
    has_action: bool,
    pub has_delete: bool,
    pub execs: Vec<ExecDelete>,
    pub print0: bool,
}

/// What one walk found.
#[derive(Debug, Default)]
pub struct Hits {
    /// Paths `-delete` was reached for, in walk order (post-order).
    pub deleted: Vec<PathBuf>,
    /// Paths each delete `-exec` received, by action id.
    pub exec: Vec<(usize, PathBuf)>,
    /// Printed paths as find prints them (for `find … | xargs`).
    pub printed: Vec<String>,
    /// Errors that stopped part of the walk (not listed).
    pub unlisted: Vec<String>,
}

pub fn is_delete_program(name: &str) -> bool {
    matches!(name, "rm" | "rmdir" | "unlink")
}

fn number(s: &str) -> Result<(Cmp, u64), String> {
    let (cmp, digits) = match s.as_bytes().first() {
        Some(b'+') => (Cmp::More, &s[1..]),
        Some(b'-') => (Cmp::Less, &s[1..]),
        _ => (Cmp::Exact, s),
    };
    digits
        .parse::<u64>()
        .map(|n| (cmp, n))
        .map_err(|_| format!("the number {s:?}"))
}

struct Parser<'a> {
    args: &'a [String],
    i: usize,
    flavor: Flavor,
    now: SystemTime,
    cwd: &'a Path,
    spec_depth: bool,
    min_depth: usize,
    max_depth: usize,
    xdev: bool,
    has_action: bool,
    has_delete: bool,
    execs: Vec<ExecDelete>,
    print0: bool,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&str> {
        self.args.get(self.i).map(String::as_str)
    }

    fn value(&mut self, prim: &str) -> Result<String, String> {
        let v = self
            .args
            .get(self.i)
            .cloned()
            .ok_or_else(|| format!("{prim} without a value"))?;
        self.i += 1;
        Ok(v)
    }

    fn or(&mut self) -> Result<Expr, String> {
        let mut left = self.and()?;
        while matches!(self.peek(), Some("-o" | "-or")) {
            self.i += 1;
            let right = self.and()?;
            left = Expr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Expr, String> {
        let mut left = self.not()?;
        loop {
            match self.peek() {
                None | Some("-o" | "-or" | ")") => return Ok(left),
                Some("," ) => return Err("the `,` operator".into()),
                Some("-a" | "-and") => {
                    self.i += 1;
                }
                _ => {}
            }
            let right = self.not()?;
            left = Expr::And(Box::new(left), Box::new(right));
        }
    }

    fn not(&mut self) -> Result<Expr, String> {
        if matches!(self.peek(), Some("!" | "-not")) {
            self.i += 1;
            return Ok(Expr::Not(Box::new(self.not()?)));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr, String> {
        let Some(p) = self.peek().map(str::to_string) else {
            return Err("an expression that ends early".into());
        };
        self.i += 1;
        let pat = |s: String| CString::new(s).map_err(|_| "a NUL byte in a pattern".to_string());
        Ok(match p.as_str() {
            "(" => {
                let e = self.or()?;
                if self.peek() != Some(")") {
                    return Err("an unclosed `(`".into());
                }
                self.i += 1;
                e
            }
            "-true" => Expr::Const(true),
            "-false" => Expr::Const(false),
            "-name" | "-iname" => Expr::Name {
                pat: pat(self.value(&p)?)?,
                fold: p == "-iname",
                whole_path: false,
            },
            "-path" | "-ipath" | "-wholename" | "-iwholename" => Expr::Name {
                pat: pat(self.value(&p)?)?,
                fold: p.starts_with("-i"),
                whole_path: true,
            },
            "-type" => {
                let v = self.value(&p)?;
                let kinds: Vec<char> = v.split(',').filter_map(|k| k.chars().next()).collect();
                if kinds.is_empty() || kinds.iter().any(|k| !"fdlpsbc".contains(*k)) {
                    return Err(format!("-type {v}"));
                }
                Expr::Type(kinds)
            }
            "-empty" => Expr::Empty,
            "-newer" => {
                let f = self.value(&p)?;
                let m = std::fs::metadata(crate::fsx::lexical(self.cwd, &f))
                    .and_then(|m| m.modified())
                    .map_err(|e| format!("-newer {f}: {e}"))?;
                Expr::Newer(m)
            }
            "-mtime" | "-atime" | "-ctime" | "-mmin" | "-amin" | "-cmin" => {
                let v = self.value(&p)?;
                let (cmp, n) = number(&v).map_err(|e| format!("{p} {e} (units are not read)"))?;
                let kind = match &p[1..2] {
                    "m" => TimeKind::Modified,
                    "a" => TimeKind::Accessed,
                    _ => TimeKind::Changed,
                };
                let unit = if p.ends_with("min") { 60 } else { 86_400 };
                Expr::Time { kind, cmp, n, unit }
            }
            "-size" => {
                let v = self.value(&p)?;
                let (num, unit) = match v.chars().last() {
                    Some('c') => (&v[..v.len() - 1], 1),
                    Some('k') => (&v[..v.len() - 1], 1024),
                    Some('M') => (&v[..v.len() - 1], 1024 * 1024),
                    Some('G') => (&v[..v.len() - 1], 1024 * 1024 * 1024),
                    Some(d) if d.is_ascii_digit() => (v.as_str(), 512),
                    _ => return Err(format!("-size {v}")),
                };
                let (cmp, n) = number(num)?;
                Expr::Size { cmp, n, unit }
            }
            "-links" | "-inum" | "-uid" | "-gid" => {
                let v = self.value(&p)?;
                let (cmp, n) = number(&v)?;
                match p.as_str() {
                    "-links" => Expr::Links(cmp, n),
                    "-inum" => Expr::Inum(cmp, n),
                    "-uid" => Expr::Uid(cmp, n),
                    _ => Expr::Gid(cmp, n),
                }
            }
            "-prune" => Expr::Prune,
            "-print" => {
                self.has_action = true;
                Expr::Print
            }
            "-print0" => {
                self.has_action = true;
                self.print0 = true;
                Expr::Print
            }
            "-ls" => {
                self.has_action = true;
                Expr::Quiet
            }
            "-printf" => {
                self.value(&p)?;
                self.has_action = true;
                Expr::Quiet
            }
            "-delete" => {
                self.has_action = true;
                self.has_delete = true;
                self.spec_depth = true;
                Expr::Delete
            }
            "-exec" | "-execdir" => {
                self.has_action = true;
                let start = self.i;
                let mut end = start;
                while end < self.args.len() && self.args[end] != ";" && self.args[end] != "+" {
                    end += 1;
                }
                if end >= self.args.len() {
                    return Err(format!("{p} without `;` or `+`"));
                }
                let batch = self.args[end] == "+";
                let cmd = &self.args[start..end];
                self.i = end + 1;
                let Some(prog) = cmd.first() else {
                    return Err(format!("{p} without a command"));
                };
                let base = crate::walk::program_name(prog);
                if !is_delete_program(&base) {
                    return Err(format!(
                        "{p} {prog}: another command runs next to the listing"
                    ));
                }
                let mut args = Vec::new();
                let mut placeholders = 0;
                for a in &cmd[1..] {
                    if a == "{}" {
                        placeholders += 1;
                    } else if a.contains("{}") {
                        return Err(format!(
                            "{p} {prog}: `{{}}` inside the word {a:?}"
                        ));
                    } else {
                        args.push(a.clone());
                    }
                }
                if placeholders != 1 {
                    return Err(format!("{p} {prog}: `{{}}` must appear once"));
                }
                let ed = ExecDelete {
                    program: base,
                    args,
                    in_dir: p == "-execdir",
                    batch,
                    id: self.execs.len(),
                };
                self.execs.push(ed.clone());
                Expr::Exec(ed)
            }
            "-ok" | "-okdir" => return Err(format!("{p} asks on the terminal")),
            "-depth" | "-d" => {
                self.spec_depth = true;
                Expr::Const(true)
            }
            "-maxdepth" | "-mindepth" => {
                let v = self.value(&p)?;
                let n: usize = v.parse().map_err(|_| format!("{p} {v}"))?;
                if p == "-maxdepth" {
                    self.max_depth = n;
                } else {
                    self.min_depth = n;
                }
                Expr::Const(true)
            }
            "-xdev" | "-mount" | "-x" => {
                self.xdev = true;
                Expr::Const(true)
            }
            "-noleaf" | "-ignore_readdir_race" | "-noignore_readdir_race" | "-nowarn"
            | "-warn" => Expr::Const(true),
            other => return Err(format!("the find primary {other}")),
        })
    }
}

/// Parse `find` arguments (after the shell's expansion). `Err` names the part
/// the guard does not read.
pub fn parse(args: &[String], flavor: Flavor, cwd: &Path) -> Result<Spec, String> {
    let mut i = 0;
    let mut follow_start = false;
    let mut starts = Vec::new();
    let mut bsd_depth = false;
    let mut xdev = false;
    while let Some(a) = args.get(i) {
        match a.as_str() {
            "-P" => {}
            "-H" => follow_start = true,
            "-L" => return Err("find -L follows every symlink".into()),
            "-E" | "-s" => {}
            "-X" => return Err("find -X".into()),
            "-x" if flavor == Flavor::Bsd => xdev = true,
            "-d" if flavor == Flavor::Bsd => bsd_depth = true,
            "-f" if flavor == Flavor::Bsd => {
                let Some(p) = args.get(i + 1) else {
                    return Err("find -f without a path".into());
                };
                starts.push(p.clone());
                i += 1;
            }
            _ if a.starts_with("-O") || a.starts_with("-D") && flavor == Flavor::Gnu => {
                if a == "-D" {
                    i += 1;
                }
            }
            _ => break,
        }
        i += 1;
    }
    while let Some(a) = args.get(i) {
        if a.starts_with('-') && a.len() > 1 || a == "(" || a == "!" || a == ")" {
            break;
        }
        starts.push(a.clone());
        i += 1;
    }
    if starts.is_empty() {
        if flavor == Flavor::Bsd {
            return Err("find without a starting path".into());
        }
        starts.push(".".into());
    }
    let rest = &args[i..];
    let mut p = Parser {
        args: rest,
        i: 0,
        flavor,
        now: SystemTime::now(),
        cwd,
        spec_depth: bsd_depth,
        min_depth: 0,
        max_depth: usize::MAX,
        xdev,
        has_action: false,
        has_delete: false,
        execs: Vec::new(),
        print0: false,
    };
    let expr = if rest.is_empty() {
        Expr::Const(true)
    } else {
        let e = p.or()?;
        if p.i != rest.len() {
            return Err(format!("the find argument {}", rest[p.i]));
        }
        e
    };
    let _ = p.flavor;
    let _ = p.now;
    Ok(Spec {
        flavor,
        follow_start,
        starts,
        expr,
        depth_first: p.spec_depth,
        min_depth: p.min_depth,
        max_depth: p.max_depth,
        xdev: p.xdev,
        has_action: p.has_action,
        has_delete: p.has_delete,
        execs: p.execs,
        print0: p.print0,
    })
}

fn fnmatch(pat: &CString, s: &[u8], fold: bool) -> bool {
    let Ok(cs) = CString::new(s) else {
        return false;
    };
    let flags = if fold { fold_flag() } else { 0 };
    // SAFETY: both pointers are valid NUL-terminated strings for the call.
    unsafe { libc::fnmatch(pat.as_ptr(), cs.as_ptr(), flags) == 0 }
}

#[cfg(target_os = "macos")]
fn fold_flag() -> libc::c_int {
    0x10 // FNM_CASEFOLD
}
#[cfg(not(target_os = "macos"))]
fn fold_flag() -> libc::c_int {
    1 << 4 // FNM_CASEFOLD (glibc)
}

fn cmp_num(cmp: Cmp, value: u64, n: u64) -> bool {
    match cmp {
        Cmp::Less => value < n,
        Cmp::More => value > n,
        Cmp::Exact => value == n,
    }
}

struct Entry<'a> {
    shown: &'a str,
    name: &'a [u8],
    meta: &'a std::fs::Metadata,
    path: &'a Path,
}

#[derive(Default)]
struct Visit {
    prune: bool,
    delete: bool,
    exec: Vec<usize>,
    print: bool,
}

impl Spec {
    fn eval(&self, e: &Expr, en: &Entry, v: &mut Visit, now: SystemTime) -> bool {
        match e {
            Expr::And(a, b) => self.eval(a, en, v, now) && self.eval(b, en, v, now),
            Expr::Or(a, b) => self.eval(a, en, v, now) || self.eval(b, en, v, now),
            Expr::Not(a) => !self.eval(a, en, v, now),
            Expr::Const(b) => *b,
            Expr::Name { pat, fold, whole_path } => {
                if *whole_path {
                    fnmatch(pat, en.shown.as_bytes(), *fold)
                } else {
                    fnmatch(pat, en.name, *fold)
                }
            }
            Expr::Type(kinds) => {
                let ft = en.meta.file_type();
                use std::os::unix::fs::FileTypeExt;
                kinds.iter().any(|k| match k {
                    'f' => ft.is_file(),
                    'd' => ft.is_dir(),
                    'l' => ft.is_symlink(),
                    'p' => ft.is_fifo(),
                    's' => ft.is_socket(),
                    'b' => ft.is_block_device(),
                    'c' => ft.is_char_device(),
                    _ => false,
                })
            }
            Expr::Empty => {
                if en.meta.is_dir() {
                    std::fs::read_dir(en.path)
                        .map(|mut r| r.next().is_none())
                        .unwrap_or(false)
                } else {
                    en.meta.is_file() && en.meta.len() == 0
                }
            }
            Expr::Newer(t) => en.meta.modified().map(|m| m > *t).unwrap_or(false),
            Expr::Time { kind, cmp, n, unit } => {
                let secs = match kind {
                    TimeKind::Modified => en.meta.mtime(),
                    TimeKind::Accessed => en.meta.atime(),
                    TimeKind::Changed => en.meta.ctime(),
                };
                let now_s = now
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                let diff = (now_s - secs).max(0) as u64;
                match (self.flavor, cmp) {
                    // GNU: `-n` and `+n` compare the exact age for minutes;
                    // days drop the fraction.
                    (Flavor::Gnu, Cmp::Less) if *unit == 60 => diff < n * unit,
                    (Flavor::Gnu, Cmp::More) if *unit == 60 => diff > n * unit,
                    (Flavor::Gnu, _) => cmp_num(*cmp, diff / unit, *n),
                    // BSD: the age rounded up to whole units.
                    (Flavor::Bsd, _) => cmp_num(*cmp, diff.div_ceil(*unit), *n),
                }
            }
            Expr::Size { cmp, n, unit } => {
                cmp_num(*cmp, en.meta.len().div_ceil(*unit), *n)
            }
            Expr::Links(c, n) => cmp_num(*c, en.meta.nlink(), *n),
            Expr::Inum(c, n) => cmp_num(*c, en.meta.ino(), *n),
            Expr::Uid(c, n) => cmp_num(*c, en.meta.uid() as u64, *n),
            Expr::Gid(c, n) => cmp_num(*c, en.meta.gid() as u64, *n),
            Expr::Prune => {
                v.prune = true;
                true
            }
            Expr::Print => {
                v.print = true;
                true
            }
            Expr::Quiet => true,
            Expr::Delete => {
                v.delete = true;
                true
            }
            Expr::Exec(ed) => {
                v.exec.push(ed.id);
                true
            }
        }
    }

    /// Walk the file system and record what each action receives.
    pub fn run(&self) -> Hits {
        self.run_in(Path::new("/"))
    }

    pub fn run_in(&self, cwd: &Path) -> Hits {
        let mut hits = Hits::default();
        let now = SystemTime::now();
        let mut count = 0usize;
        for start in &self.starts {
            let path = crate::fsx::lexical(cwd, start);
            let path = if start.ends_with('/') || self.follow_start {
                crate::fsx::canonical_prefix(&path)
            } else {
                crate::fsx::resolve(cwd, start).real
            };
            let meta = if start.ends_with('/') || self.follow_start {
                std::fs::metadata(&path)
            } else {
                std::fs::symlink_metadata(&path)
            };
            let Ok(meta) = meta else { continue };
            let dev = meta.dev();
            let name = Path::new(start)
                .file_name()
                .map(|n| n.as_bytes().to_vec())
                .unwrap_or_else(|| start.as_bytes().to_vec());
            if let Err(e) = self.visit(start, &name, &path, &meta, 0, dev, now, &mut hits, &mut count) {
                hits.unlisted.push(e);
                return hits;
            }
        }
        hits
    }

    #[allow(clippy::too_many_arguments)]
    fn visit(
        &self,
        shown: &str,
        name: &[u8],
        path: &Path,
        meta: &std::fs::Metadata,
        depth: usize,
        dev: u64,
        now: SystemTime,
        hits: &mut Hits,
        count: &mut usize,
    ) -> Result<(), String> {
        *count += 1;
        if *count > MAX_ENTRIES {
            return Err(format!("find visits more than {MAX_ENTRIES} entries"));
        }
        if (*count).is_multiple_of(256) {
            deadline::check()?;
        }
        let entry = Entry {
            shown,
            name,
            meta,
            path,
        };
        let in_range = depth >= self.min_depth && depth <= self.max_depth;
        let mut v = Visit::default();
        if in_range && !self.depth_first {
            let r = self.eval(&self.expr, &entry, &mut v, now);
            self.record(&v, r, shown, path, hits);
        }
        let descend = meta.is_dir()
            && depth < self.max_depth
            && !(v.prune && !self.depth_first)
            && !(self.xdev && meta.dev() != dev);
        if descend {
            match std::fs::read_dir(path) {
                Ok(rd) => {
                    let mut children: Vec<_> = rd.filter_map(|e| e.ok()).collect();
                    children.sort_by_key(|e| e.file_name());
                    for c in children {
                        let cname = c.file_name();
                        let cpath = c.path();
                        let Ok(cmeta) = std::fs::symlink_metadata(&cpath) else {
                            continue;
                        };
                        let cshown = if shown.ends_with('/') && self.flavor == Flavor::Gnu {
                            format!("{shown}{}", cname.to_string_lossy())
                        } else {
                            format!("{shown}/{}", cname.to_string_lossy())
                        };
                        self.visit(&cshown, cname.as_bytes(), &cpath, &cmeta, depth + 1, dev, now, hits, count)?;
                    }
                }
                Err(e) => hits
                    .unlisted
                    .push(format!("find cannot read {}: {e}", path.display())),
            }
        }
        if in_range && self.depth_first {
            let mut v = Visit::default();
            let r = self.eval(&self.expr, &entry, &mut v, now);
            self.record(&v, r, shown, path, hits);
        }
        Ok(())
    }

    fn record(&self, v: &Visit, result: bool, shown: &str, path: &Path, hits: &mut Hits) {
        if v.delete {
            hits.deleted.push(path.to_path_buf());
        }
        for id in &v.exec {
            hits.exec.push((*id, path.to_path_buf()));
        }
        if v.print || (!self.has_action && result) {
            hits.printed.push(shown.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_and_walks() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("sub/deep")).unwrap();
        std::fs::write(root.join("a.o"), "1").unwrap();
        std::fs::write(root.join("sub/b.o"), "1").unwrap();
        std::fs::write(root.join("sub/deep/c.c"), "1").unwrap();
        let spec = parse(&s(&[".", "-name", "*.o", "-delete"]), Flavor::Bsd, &root).unwrap();
        let hits = spec.run_in(&root);
        let mut got = hits.deleted.clone();
        got.sort();
        assert_eq!(got, vec![root.join("a.o"), root.join("sub/b.o")]);
        let spec = parse(&s(&[".", "-type", "f", "-not", "-name", "*.o"]), Flavor::Bsd, &root).unwrap();
        assert_eq!(spec.run_in(&root).printed, vec!["./sub/deep/c.c"]);
        assert!(parse(&s(&[".", "-regex", "x"]), Flavor::Bsd, &root).is_err());
        assert!(parse(&s(&[".", "-name", "x", "-exec", "touch", "{}", ";"]), Flavor::Bsd, &root).is_err());
        let spec = parse(&s(&[".", "-path", "./sub", "-prune", "-o", "-name", "*.o", "-print"]), Flavor::Bsd, &root).unwrap();
        assert_eq!(spec.run_in(&root).printed, vec!["./a.o"]);
    }
}
