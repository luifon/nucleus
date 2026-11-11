//! Inline interpreter code (ADR-041 §1.6 as read by the coordinator: inline
//! code is refused only when it contains a delete, overwrite or
//! process-start call; script files and build tools pass).
//!
//! Two parts:
//! - `code_args` finds the inline code in an interpreter's arguments with
//!   each interpreter's option rules, short-option clusters included
//!   (`python3 -Ic`, `perl -lne`, `node -pe`, `--eval=`; review finding H9).
//!   Arguments it cannot read are refused.
//! - `delete_call` reads the code's names. It is a name check, not a parser
//!   of each language. It follows Python's `import … as`, `from … import`, and
//!   refuses dynamic access (`__import__`, `getattr`, `importlib`, `eval`,
//!   `exec`; finding M6). Code that deletes through a name not in these lists
//!   passes; the write sandbox (ADR-041 layer 2) is the layer for it.

use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Python,
    Node,
    Deno,
    Perl,
    Ruby,
    Php,
    Lua,
    R,
    Awk,
    AppleScript,
    PowerShell,
}

impl Lang {
    pub fn for_program(name: &str) -> Option<Lang> {
        if name.starts_with("python") || name == "pypy" || name == "pypy3" {
            return Some(Lang::Python);
        }
        Some(match name {
            "node" | "nodejs" | "bun" => Lang::Node,
            "deno" => Lang::Deno,
            "perl" => Lang::Perl,
            "ruby" => Lang::Ruby,
            "php" => Lang::Php,
            "lua" | "luajit" => Lang::Lua,
            "Rscript" | "R" => Lang::R,
            "awk" | "gawk" | "mawk" | "nawk" => Lang::Awk,
            "osascript" => Lang::AppleScript,
            "pwsh" | "powershell" => Lang::PowerShell,
            _ => return None,
        })
    }
}

/// Where an interpreter's program comes from.
#[derive(Debug, PartialEq, Eq)]
pub enum Source {
    /// Inline code (one or more pieces).
    Code(Vec<String>),
    /// A script file or module: not read (§1.6).
    Script,
    /// The standard input (`python3 -`, no arguments).
    Stdin,
}

/// The edited files of an in-place edit: `perl -i[ext]`, `ruby -i[ext]`
/// (the rest of the option cluster is the backup extension) and `gawk -i
/// inplace` / `--include=inplace`. `None`: the command does not edit in
/// place. The result holds argument indices. Without `-e` (perl, ruby) or
/// `-f`/`-e`/`--source` (gawk) the first operand is the program; gawk
/// operands `name=value` are assignments, not files.
pub fn inplace_files(lang: Lang, args: &[Option<String>]) -> Result<Option<Vec<usize>>, String> {
    let mut inplace = false;
    let mut code_given = false;
    let mut i = 0;
    match lang {
        Lang::Perl | Lang::Ruby => {
            let valued: &str = if lang == Lang::Perl { "IMmxCFdD" } else { "rICEFKTWx" };
            let digits: &str = if lang == Lang::Perl { "l0" } else { "0" };
            let flags: &str = if lang == Lang::Perl { "napswWXtTuUvcS" } else { "napswvdcyhSUl" };
            while i < args.len() {
                let Some(a) = &args[i] else { break };
                if a == "--" {
                    i += 1;
                    break;
                }
                if a == "-" || !a.starts_with('-') {
                    break;
                }
                if a.starts_with("--") {
                    i += 1;
                    continue;
                }
                let cs: Vec<char> = a[1..].chars().collect();
                let mut k = 0;
                while k < cs.len() {
                    let c = cs[k];
                    if c == 'e' || (c == 'E' && lang == Lang::Perl) {
                        code_given = true;
                        if k + 1 == cs.len() {
                            i += 1;
                        }
                        break;
                    }
                    if c == 'i' {
                        inplace = true;
                        break;
                    }
                    if digits.contains(c) {
                        k += 1;
                        while k < cs.len() && cs[k].is_ascii_hexdigit() {
                            k += 1;
                        }
                        continue;
                    }
                    if valued.contains(c) {
                        if k + 1 == cs.len() && matches!(c, 'I' | 'r' | 'C' | 'E' | 'F' | 'W' | 'x') && lang == Lang::Ruby {
                            i += 1;
                        }
                        break;
                    }
                    if !flags.contains(c) {
                        if inplace {
                            return Err(format!("the option -{c}"));
                        }
                        return Ok(None);
                    }
                    k += 1;
                }
                i += 1;
            }
        }
        Lang::Awk => {
            while i < args.len() {
                let Some(a) = &args[i] else { break };
                if a == "--" {
                    i += 1;
                    break;
                }
                if a == "-" || !a.starts_with('-') {
                    break;
                }
                if let Some(long) = a.strip_prefix("--") {
                    let (k, v) = match long.split_once('=') {
                        Some((k, v)) => (k, Some(v.to_string())),
                        None => (long, None),
                    };
                    let takes = matches!(k, "include" | "file" | "source" | "exec" | "assign" | "field-separator" | "load");
                    let value = if takes && v.is_none() {
                        i += 1;
                        args.get(i).cloned().flatten()
                    } else {
                        v
                    };
                    match k {
                        "include" if matches!(value.as_deref(), Some("inplace" | "inplace.awk")) => inplace = true,
                        "file" | "source" | "exec" => code_given = true,
                        _ => {}
                    }
                    if k == "exec" {
                        i += 1;
                        break;
                    }
                    i += 1;
                    continue;
                }
                let cs: Vec<char> = a[1..].chars().collect();
                let c = cs[0];
                let attached: String = cs[1..].iter().collect();
                if matches!(c, 'F' | 'v' | 'f' | 'i' | 'e' | 'E' | 'l') {
                    let value = if attached.is_empty() {
                        i += 1;
                        args.get(i).cloned().flatten()
                    } else {
                        Some(attached)
                    };
                    match c {
                        'i' if matches!(value.as_deref(), Some("inplace" | "inplace.awk")) => inplace = true,
                        'f' | 'e' | 'E' => code_given = true,
                        _ => {}
                    }
                    i += 1;
                    if c == 'E' {
                        break;
                    }
                    continue;
                }
                i += 1;
            }
        }
        _ => return Ok(None),
    }
    if !inplace {
        return Ok(None);
    }
    let mut files: Vec<usize> = (i..args.len()).collect();
    if !code_given && !files.is_empty() {
        files.remove(0);
    }
    if lang == Lang::Awk {
        files.retain(|&j| {
            args[j].as_deref().is_none_or(|w| {
                let name = w.split_once('=').map(|(n, _)| n);
                !name.is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !n.starts_with(|c: char| c.is_ascii_digit()))
            })
        });
    }
    Ok(Some(files))
}

/// Find the program text in the arguments. `args` are literal values; `None`
/// marks an argument that is not literal. `Err` names what cannot be read.
pub fn code_args(lang: Lang, args: &[Option<String>]) -> Result<Source, String> {
    let lit = |i: usize| -> Result<String, String> {
        args.get(i)
            .ok_or_else(|| "an option without its value".to_string())?
            .clone()
            .ok_or_else(|| "the inline code is not literal".to_string())
    };
    let mut codes = Vec::new();
    let mut i = 0;
    match lang {
        Lang::Python => {
            while i < args.len() {
                let Some(a) = &args[i] else {
                    return Ok(Source::Script);
                };
                if a == "-" {
                    return Ok(Source::Stdin);
                }
                if a == "--" || !a.starts_with('-') {
                    return Ok(if i + usize::from(a == "--") < args.len() { Source::Script } else { Source::Stdin });
                }
                if a.starts_with("--") {
                    if a == "--check-hash-based-pycs" {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                let cs: Vec<char> = a[1..].chars().collect();
                let mut k = 0;
                while k < cs.len() {
                    match cs[k] {
                        'c' => {
                            let rest: String = cs[k + 1..].iter().collect();
                            codes.push(if rest.is_empty() { lit(i + 1)? } else { rest });
                            return Ok(Source::Code(codes));
                        }
                        'm' => return Ok(Source::Script),
                        'W' | 'X' => {
                            if k + 1 == cs.len() {
                                i += 1;
                            }
                            k = cs.len();
                            continue;
                        }
                        c if "bBdEhiIOPqsSuvVx?".contains(c) => {}
                        c => return Err(format!("the python option -{c}")),
                    }
                    k += 1;
                }
                i += 1;
            }
            Ok(Source::Stdin)
        }
        Lang::Node => {
            // Every code option counts wherever it is (node and bun read
            // options before the script; reading more is safe).
            let mut script = false;
            while i < args.len() {
                let Some(a) = &args[i] else {
                    if i > 0 && args[i - 1].as_deref().is_some_and(is_node_code_flag) {
                        return Err("the inline code is not literal".into());
                    }
                    i += 1;
                    continue;
                };
                if a == "--" {
                    break;
                }
                if let Some(v) = a.strip_prefix("--eval=").or_else(|| a.strip_prefix("--print=")) {
                    codes.push(v.to_string());
                } else if is_node_code_flag(a) {
                    codes.push(lit(i + 1)?);
                    i += 1;
                } else if !a.starts_with('-') {
                    script = true;
                }
                i += 1;
            }
            Ok(if !codes.is_empty() {
                Source::Code(codes)
            } else if script {
                Source::Script
            } else {
                Source::Stdin
            })
        }
        Lang::Deno => {
            let words: Vec<&Option<String>> = args.iter().collect();
            if words.first().and_then(|w| w.as_deref()) != Some("eval") {
                return Ok(Source::Script);
            }
            for w in words.iter().skip(1) {
                match w {
                    None => return Err("the inline code is not literal".into()),
                    Some(a) if a.starts_with('-') => {}
                    Some(a) => codes.push(a.clone()),
                }
            }
            Ok(Source::Code(codes))
        }
        Lang::Perl | Lang::Ruby => {
            // Letters whose value is the rest of the cluster, letters that
            // take only digits, and plain flags.
            let valued: &str = if lang == Lang::Perl { "iIMmxCFdD" } else { "irICEFKTWx" };
            let digits: &str = if lang == Lang::Perl { "l0" } else { "0" };
            let flags: &str = if lang == Lang::Perl { "napswWXtTuUvcS" } else { "napswvdcyhSUl" };
            let mut script = false;
            while i < args.len() {
                let Some(a) = &args[i] else {
                    return if codes.is_empty() { Ok(Source::Script) } else { Ok(Source::Code(codes)) };
                };
                if a == "--" || a == "-" || !a.starts_with('-') {
                    script = codes.is_empty() && a != "-";
                    break;
                }
                if a.starts_with("--") {
                    i += 1;
                    continue;
                }
                let cs: Vec<char> = a[1..].chars().collect();
                let mut k = 0;
                while k < cs.len() {
                    let c = cs[k];
                    if c == 'e' || (c == 'E' && lang == Lang::Perl) {
                        let rest: String = cs[k + 1..].iter().collect();
                        if rest.is_empty() {
                            codes.push(lit(i + 1)?);
                            i += 1;
                        } else {
                            codes.push(rest);
                        }
                        break;
                    }
                    if digits.contains(c) {
                        k += 1;
                        while k < cs.len() && cs[k].is_ascii_digit() {
                            k += 1;
                        }
                        continue;
                    }
                    if valued.contains(c) {
                        if k + 1 == cs.len() && matches!(c, 'I' | 'r' | 'C' | 'E' | 'F' | 'W' | 'x') && lang == Lang::Ruby {
                            i += 1;
                        }
                        break;
                    }
                    if !flags.contains(c) {
                        return Err(format!("the {} option -{c}", if lang == Lang::Perl { "perl" } else { "ruby" }));
                    }
                    k += 1;
                }
                i += 1;
            }
            Ok(if !codes.is_empty() {
                Source::Code(codes)
            } else if script {
                Source::Script
            } else {
                Source::Stdin
            })
        }
        Lang::Php | Lang::Lua | Lang::R | Lang::AppleScript => {
            let code_flags: &[&str] = match lang {
                Lang::Php => &["-r", "-B", "-R", "-E"],
                _ => &["-e"],
            };
            let valued: &[&str] = match lang {
                Lang::Php => &["-c", "-d", "-z", "-f", "-F"],
                Lang::Lua => &["-l"],
                Lang::AppleScript => &["-l", "-s"],
                _ => &[],
            };
            let mut script = false;
            while i < args.len() {
                let Some(a) = &args[i] else {
                    return Err("an argument is not literal".into());
                };
                if code_flags.contains(&a.as_str()) {
                    codes.push(lit(i + 1)?);
                    i += 2;
                    continue;
                }
                if let Some(f) = code_flags.iter().find(|f| a.starts_with(**f) && a.len() > f.len()) {
                    codes.push(a[f.len()..].to_string());
                } else if valued.contains(&a.as_str()) {
                    if lang == Lang::Php && (a == "-f" || a == "-F") {
                        script = true;
                    }
                    i += 1;
                } else if !a.starts_with('-') {
                    script = true;
                    break;
                }
                i += 1;
            }
            Ok(if !codes.is_empty() {
                Source::Code(codes)
            } else if script {
                Source::Script
            } else {
                Source::Stdin
            })
        }
        Lang::Awk => {
            while i < args.len() {
                let Some(a) = &args[i] else {
                    return Err("an awk argument is not literal".into());
                };
                match a.as_str() {
                    // `-i lib` loads a library (gawk; `-i inplace` edits in
                    // place, see `inplace_files`).
                    "-F" | "-v" | "-i" | "--include" => i += 2,
                    "-f" | "--file" => return Ok(Source::Script),
                    "-e" | "--source" => {
                        codes.push(lit(i + 1)?);
                        i += 2;
                    }
                    "--" => {
                        if codes.is_empty() {
                            codes.push(lit(i + 1)?);
                        }
                        return Ok(Source::Code(codes));
                    }
                    _ if a.starts_with("-F") || a.starts_with("-v") || a.starts_with("-i") || a.starts_with("--include=") => i += 1,
                    _ if a.starts_with("--source=") => {
                        codes.push(a["--source=".len()..].to_string());
                        i += 1;
                    }
                    _ if a.starts_with('-') && a.len() > 1 => {
                        return Err(format!("the awk option {a}"));
                    }
                    _ => {
                        if codes.is_empty() {
                            codes.push(a.clone());
                        }
                        return Ok(Source::Code(codes));
                    }
                }
            }
            if codes.is_empty() {
                Err("awk without a program".into())
            } else {
                Ok(Source::Code(codes))
            }
        }
        Lang::PowerShell => {
            while i < args.len() {
                let Some(a) = &args[i] else {
                    return Err("a PowerShell argument is not literal".into());
                };
                let low = a.to_ascii_lowercase();
                if matches!(low.as_str(), "-c" | "-command" | "-encodedcommand" | "-e" | "-ec") {
                    if low.starts_with("-e") {
                        return Err("PowerShell -EncodedCommand".into());
                    }
                    let rest: Result<Vec<String>, String> = args[i + 1..]
                        .iter()
                        .map(|x| x.clone().ok_or_else(|| "the code is not literal".to_string()))
                        .collect();
                    return Ok(Source::Code(vec![rest?.join(" ")]));
                }
                if !a.starts_with('-') {
                    return Ok(Source::Script);
                }
                i += 1;
            }
            Ok(Source::Stdin)
        }
    }
}

fn is_node_code_flag(a: &str) -> bool {
    matches!(a, "-e" | "--eval" | "-p" | "--print")
        || (a.starts_with('-')
            && !a.starts_with("--")
            && a.len() > 2
            && a[1..].chars().all(|c| c.is_ascii_alphabetic())
            && (a.contains('e') || a.contains('p')))
}

/// Full dotted names, or prefixes ending in `*`.
const PYTHON: &[&str] = &[
    "os.remove", "os.unlink", "os.rmdir", "os.removedirs", "os.system", "os.popen",
    "os.truncate", "os.ftruncate", "os.replace", "os.rename", "os.renames", "os.exec*",
    "os.spawn*", "os.posix_spawn*", "os.fork*", "shutil.rmtree", "shutil.move", "shutil.copy*",
    "subprocess", "subprocess.*", "pty.spawn", "commands.*", "importlib*", "builtins.*",
];
/// A last name segment that matches whatever object it is called on.
const PYTHON_METHODS: &[&str] = &[
    "unlink", "rmdir", "rmtree", "removedirs", "write_text", "write_bytes", "truncate",
    "__import__", "getattr", "eval", "exec", "system", "popen",
];

const NODE: &[&str] = &["child_process", "fs.promises.*", "Deno.*", "Bun.spawn*", "Bun.write", "Bun.file"];
const NODE_METHODS: &[&str] = &[
    "rm", "rmSync", "unlink", "unlinkSync", "rmdir", "rmdirSync", "truncate", "truncateSync",
    "ftruncate", "ftruncateSync", "writeFile", "writeFileSync", "rename", "renameSync",
    "copyFile", "copyFileSync", "cp", "cpSync", "createWriteStream", "execSync", "exec",
    "execFile", "execFileSync", "spawn", "spawnSync", "fork", "eval", "Function", "remove",
    "removeSync", "emptyDir", "emptyDirSync", "outputFile", "outputFileSync",
];

const PERL_METHODS: &[&str] = &[
    "unlink", "rmdir", "system", "exec", "qx", "truncate", "rmtree", "remove_tree", "rename",
    "eval", "fork", "pipe",
];

const RUBY: &[&str] = &[
    "File.delete", "File.unlink", "File.write", "File.rename", "FileUtils.*", "Dir.rmdir",
    "Dir.delete", "Dir.unlink", "Open3.*", "IO.popen", "IO.write", "Process.spawn",
    "Kernel.*",
];
const RUBY_METHODS: &[&str] = &[
    "system", "exec", "spawn", "truncate", "rm_rf", "rm_r", "rm", "remove_dir", "remove_entry",
    "eval", "instance_eval", "send", "public_send", "fork", "syscall",
];

const PHP_METHODS: &[&str] = &[
    "unlink", "rmdir", "exec", "system", "shell_exec", "passthru", "popen", "proc_open",
    "pcntl_exec", "ftruncate", "file_put_contents", "rename", "copy", "eval", "assert",
    "call_user_func", "call_user_func_array", "create_function",
];
const LUA: &[&str] = &["os.remove", "os.execute", "os.rename", "io.popen", "io.open", "load*", "dofile"];
const R_METHODS: &[&str] = &[
    "unlink", "file.remove", "system", "system2", "shell", "file.rename", "writeLines",
    "write", "write.csv", "saveRDS", "save", "file.copy", "eval", "parse", "do.call",
];
const POWERSHELL: &[&str] = &[
    "remove-item", "rm", "ri", "del", "erase", "rd", "rmdir", "clear-content", "set-content",
    "out-file", "start-process", "invoke-expression", "iex", "invoke-command", "icm",
    "move-item", "mv", "copy-item", "cp", "new-item",
];

/// The first delete, overwrite or process-start name in `code`, if any.
pub fn delete_call(lang: Lang, code: &str) -> Option<String> {
    match lang {
        Lang::Perl | Lang::Ruby | Lang::Php if code.contains('`') => {
            return Some("a backtick command".into())
        }
        Lang::Ruby if code.contains("%x") => return Some("%x".into()),
        Lang::Perl if code.contains("open") && code.contains('>') => {
            return Some("open with a write mode".into())
        }
        Lang::Perl if code.contains("open") && code.contains('|') => {
            return Some("open with a pipe".into())
        }
        Lang::Ruby if code.contains("open") && code.contains('|') => {
            return Some("open with a pipe".into())
        }
        Lang::Awk => return awk_call(code),
        Lang::AppleScript => {
            let low = code.to_ascii_lowercase();
            for w in ["do shell script", "doshellscript", "delete", "remove", "move", "write"] {
                if low.contains(w) {
                    return Some(w.to_string());
                }
            }
            return None;
        }
        Lang::PowerShell => {
            let low = code.to_ascii_lowercase();
            for n in names(&low) {
                if POWERSHELL.contains(&n.as_str()) {
                    return Some(n);
                }
            }
            if low.contains('&') || low.contains('>') {
                return Some("an operator that runs a command or writes a file".into());
            }
            return None;
        }
        _ => {}
    }
    let (full, methods): (&[&str], &[&str]) = match lang {
        Lang::Python => (PYTHON, PYTHON_METHODS),
        Lang::Node | Lang::Deno => (NODE, NODE_METHODS),
        Lang::Perl => (&[], PERL_METHODS),
        Lang::Ruby => (RUBY, RUBY_METHODS),
        Lang::Php => (&[], PHP_METHODS),
        Lang::Lua => (LUA, &[]),
        Lang::R => (&[], R_METHODS),
        _ => (&[], &[]),
    };
    let aliases = if lang == Lang::Python {
        match python_aliases(code) {
            Ok(a) => a,
            Err(why) => return Some(why),
        }
    } else {
        BTreeMap::new()
    };
    if lang == Lang::Python {
        if let Some(w) = python_open_write(code) {
            return Some(w);
        }
    }
    for raw in names(code) {
        let name = resolve_alias(&raw, &aliases);
        for n in [&raw, &name] {
            let last = n.rsplit('.').next().unwrap_or(n);
            if methods.contains(&last) {
                return Some(n.clone());
            }
            for pat in full {
                let hit = if let Some(prefix) = pat.strip_suffix('*') {
                    n.starts_with(prefix)
                } else {
                    n == pat || n.starts_with(&format!("{pat}."))
                };
                if hit {
                    return Some(n.clone());
                }
            }
        }
    }
    None
}

/// `import a.b as c`, `import a, b`, `from a import b as c, d`: local name →
/// full name. A star import from a module of concern is refused.
fn python_aliases(code: &str) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    for stmt in code.split([';', '\n']) {
        let t = stmt.trim();
        if let Some(rest) = t.strip_prefix("import ") {
            for part in rest.split(',') {
                let mut w = part.split_whitespace();
                let (Some(module), alias) = (w.next(), w.nth(1)) else { continue };
                let local = alias.unwrap_or_else(|| module.split('.').next().unwrap_or(module));
                let full = if alias.is_some() { module } else { local };
                map.insert(local.to_string(), full.to_string());
            }
        } else if let Some(rest) = t.strip_prefix("from ") {
            let Some((module, names)) = rest.split_once(" import ") else { continue };
            let module = module.trim();
            let names = names.trim().trim_start_matches('(').trim_end_matches(')');
            if names.trim() == "*" {
                if ["os", "shutil", "subprocess", "pathlib", "pty"].contains(&module) {
                    return Err(format!("from {module} import *"));
                }
                continue;
            }
            for part in names.split(',') {
                let mut w = part.split_whitespace();
                let (Some(name), alias) = (w.next(), w.nth(1)) else { continue };
                map.insert(alias.unwrap_or(name).to_string(), format!("{module}.{name}"));
            }
        }
    }
    Ok(map)
}

fn resolve_alias(name: &str, aliases: &BTreeMap<String, String>) -> String {
    let (first, rest) = match name.split_once('.') {
        Some((f, r)) => (f, Some(r)),
        None => (name, None),
    };
    match (aliases.get(first), rest) {
        (Some(full), Some(r)) => format!("{full}.{r}"),
        (Some(full), None) => full.clone(),
        (None, _) => name.to_string(),
    }
}

/// `open(…, 'w')` and the other truncating modes.
fn python_open_write(code: &str) -> Option<String> {
    let mut from = 0;
    while let Some(at) = code[from..].find("open(") {
        let start = from + at + 5;
        let end = code[start..].find(')').map(|e| start + e).unwrap_or(code.len());
        let args = &code[start..end];
        for q in ['\'', '"'] {
            for mode in ["w", "wb", "w+", "wt", "r+", "rb+", "r+b", "a", "ab", "x"] {
                if args.contains(&format!("{q}{mode}{q}")) && mode.contains(['w', '+']) {
                    return Some(format!("open with mode {mode}"));
                }
            }
        }
        if args.contains("mode=") {
            return Some("open with a mode argument".into());
        }
        from = start;
    }
    None
}

/// awk: `system(`, `| getline`, `print … |`, `print … > file` outside
/// strings and parentheses.
fn awk_call(code: &str) -> Option<String> {
    let stripped = strip_strings(code);
    if stripped.contains("system") {
        return Some("system".into());
    }
    if stripped.contains("getline") && stripped.contains('|') {
        return Some("a command piped into getline".into());
    }
    // Statements that print: check for a top-level `>` or `|`.
    for stmt in stripped.split([';', '\n', '{', '}']) {
        let t = stmt.trim_start();
        if !(t.starts_with("print") || t.starts_with("printf")) {
            continue;
        }
        let mut depth = 0i32;
        let b: Vec<char> = t.chars().collect();
        for (i, c) in b.iter().enumerate() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                '>' if depth == 0 => return Some("print to a file".into()),
                '|' if depth == 0 && b.get(i + 1) != Some(&'|') && (i == 0 || b[i - 1] != '|') => {
                    return Some("print to a command".into())
                }
                _ => {}
            }
        }
    }
    None
}

fn strip_strings(code: &str) -> String {
    let mut out = String::new();
    let mut in_str = false;
    let mut esc = false;
    for c in code.chars() {
        if in_str {
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        if c == '"' {
            in_str = true;
            out.push_str("\"\"");
        } else {
            out.push(c);
        }
    }
    out
}

/// Dotted names in source text: `[A-Za-z_$][A-Za-z0-9_$]*(\.name)*`.
fn names(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        let t = cur.trim_matches('.').to_string();
        if !t.is_empty() && !t.starts_with(|c: char| c.is_ascii_digit()) {
            out.push(t);
        }
        cur.clear();
    };
    for c in code.chars() {
        if c.is_alphanumeric() || c == '_' || c == '$' || c == '.' {
            cur.push(c);
        } else {
            flush(&mut cur, &mut out);
        }
    }
    flush(&mut cur, &mut out);
    // PowerShell cmdlet names contain `-`: add them as whole words too.
    for w in code.split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_')) {
        if w.contains('-') && !w.starts_with('-') {
            out.push(w.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some(v: &[&str]) -> Vec<Option<String>> {
        v.iter().map(|s| Some(s.to_string())).collect()
    }

    #[test]
    fn python_calls() {
        for c in [
            "import os; os.remove('x')",
            "import shutil;shutil.rmtree(p)",
            "from pathlib import Path; Path('a').unlink()",
            "import subprocess; subprocess.run(['ls'])",
            "os.execvp('rm', [])",
            "__import__('os').remove('victim')",
            "import os as o; o.remove('victim')",
            "from os import remove; remove('victim')",
            "open('f','w').write('')",
            "import os; os.replace('a','b')",
        ] {
            assert!(delete_call(Lang::Python, c).is_some(), "{c}");
        }
        assert_eq!(delete_call(Lang::Python, "import json,sys; print(json.load(sys.stdin)['a'])"), None);
        assert_eq!(delete_call(Lang::Python, "import os; print(os.getcwd()); l=[1]; l.remove(1)"), None);
    }

    #[test]
    fn other_languages() {
        assert!(delete_call(Lang::Node, "require('fs').rmSync('x',{recursive:true})").is_some());
        assert!(delete_call(Lang::Node, "require('child_process').execSync('ls')").is_some());
        assert!(delete_call(Lang::Node, "require('fs').writeFileSync('x','')").is_some());
        assert_eq!(delete_call(Lang::Node, "console.log(JSON.parse(process.argv[1]))"), None);
        assert!(delete_call(Lang::Perl, "unlink 'x'").is_some());
        assert!(delete_call(Lang::Perl, "print `ls`").is_some());
        assert_eq!(delete_call(Lang::Perl, "print 1+1"), None);
        assert!(delete_call(Lang::Ruby, "require 'fileutils'; FileUtils.rm_rf('x')").is_some());
        assert!(delete_call(Lang::Ruby, "File.delete('x')").is_some());
        assert_eq!(delete_call(Lang::Ruby, "puts 1"), None);
        assert!(delete_call(Lang::Awk, "BEGIN{system(\"rm victim\")}").is_some());
        assert!(delete_call(Lang::Awk, "{print $1 > \"out\"}").is_some());
        assert!(delete_call(Lang::Awk, "{print $1 | \"sh\"}").is_some());
        assert_eq!(delete_call(Lang::Awk, "$3 > 100 {print $1}"), None);
        assert_eq!(delete_call(Lang::Awk, "a || b {print (x > y)}"), None);
        assert!(delete_call(Lang::Php, "unlink('x');").is_some());
        assert!(delete_call(Lang::AppleScript, "do shell script \"rm victim\"").is_some());
        assert!(delete_call(Lang::Lua, "os.remove('x')").is_some());
        assert!(delete_call(Lang::R, "unlink('x')").is_some());
        assert!(delete_call(Lang::Deno, "Deno.removeSync('x')").is_some());
    }

    #[test]
    fn option_clusters() {
        assert_eq!(code_args(Lang::Python, &some(&["-Ic", "code"])).unwrap(), Source::Code(vec!["code".into()]));
        assert_eq!(code_args(Lang::Python, &some(&["-cprint(1)"])).unwrap(), Source::Code(vec!["print(1)".into()]));
        assert_eq!(code_args(Lang::Python, &some(&["script.py", "-c", "x"])).unwrap(), Source::Script);
        assert_eq!(code_args(Lang::Python, &some(&["-m", "pytest"])).unwrap(), Source::Script);
        assert_eq!(code_args(Lang::Node, &some(&["-pe", "c"])).unwrap(), Source::Code(vec!["c".into()]));
        assert_eq!(code_args(Lang::Node, &some(&["--eval=c"])).unwrap(), Source::Code(vec!["c".into()]));
        assert_eq!(code_args(Lang::Perl, &some(&["-le", "c"])).unwrap(), Source::Code(vec!["c".into()]));
        assert_eq!(code_args(Lang::Perl, &some(&["-ne", "c", "names"])).unwrap(), Source::Code(vec!["c".into()]));
        assert_eq!(code_args(Lang::Perl, &some(&["-pi.bak", "-e", "c", "f"])).unwrap(), Source::Code(vec!["c".into()]));
        assert_eq!(code_args(Lang::Ruby, &some(&["-ne", "c"])).unwrap(), Source::Code(vec!["c".into()]));
        assert_eq!(code_args(Lang::Awk, &some(&["-F:", "{print}", "f"])).unwrap(), Source::Code(vec!["{print}".into()]));
        assert!(code_args(Lang::Python, &some(&["-Z", "x"])).is_err());
    }
}
