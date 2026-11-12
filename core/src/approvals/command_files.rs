//! What a reminder command shows and which files it runs (ADR-041 M7,
//! review round 2 N3).
//!
//! The operator approves a reminder command from its text. Two things can
//! make that text differ from what runs:
//!
//! - **Hidden characters.** Control characters (`\r`, ANSI escapes) and
//!   format characters (the bidirectional overrides and isolates, zero-width
//!   characters) change how the text is displayed in WhatsApp, on the
//!   dashboard and in a terminal, while the shell runs the bytes. [`visible`]
//!   writes every such character as a `\u{…}` escape, so the displayed text
//!   has one visible sign for each character the shell receives. Every place
//!   that shows a reminder command to the operator uses it.
//! - **Script files.** `sh memory/check.sh` or `node script.mjs` runs
//!   whatever the file holds at each tick. [`files_of`] lists the files a
//!   command runs: a program named by a path, the script argument of an
//!   interpreter (`sh`, `bash`, `node`, `python3`, …) and the file of
//!   `source` or `.`, with the SHA-256 of each (or `absent`). The approval
//!   and the record bind those hashes, and the tick runs the command only
//!   while every listed file still has its recorded hash and the command
//!   still names exactly those files. A changed script needs a new approval.
//!
//! Limits, shown in the notice: a path built while the command runs (a
//! parameter expansion other than `$NUCLEUS_WORKSPACE_ROOT` and `$HOME`, a
//! command substitution) is not known before it runs; it is listed as
//! "not known" and its content is not covered. A program found through
//! `PATH` (a bare name such as `node`) is not hashed, and neither are the
//! files of the operating system (`/bin`, `/sbin`, `/usr/bin`, `/usr/sbin`,
//! `/usr/libexec`, `/System`), which the workspace user cannot change.
//! Files that a script itself reads (a module that `node` imports) are not
//! listed.

use super::shell::{self, Arg};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// One file a command runs, as recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHash {
    /// Absolute path.
    pub path: String,
    /// The SHA-256 of the content in hex, `absent` when nothing is there,
    /// `not-a-file` for a folder or a special file, `unreadable` when it
    /// cannot be read.
    pub sha256: String,
}

/// The files a command runs and the script positions whose path is not
/// known before it runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandFiles {
    pub files: Vec<FileHash>,
    /// The raw words in a script position that depend on the run (a
    /// parameter expansion, a substitution), or a note that the command
    /// could not be read.
    pub unknown: Vec<String>,
}

/// Programs that run a script file named by their first operand.
const INTERPRETERS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ksh", "fish", "node", "nodejs", "deno", "bun", "tsx", "ts-node", "python", "python2", "python3",
    "ruby", "perl", "php", "osascript", "Rscript", "lua", "awk", "gawk", "swift",
];

/// Folders the workspace user cannot write.
const SYSTEM_DIRS: &[&str] = &["/bin/", "/sbin/", "/usr/bin/", "/usr/sbin/", "/usr/libexec/", "/System/"];

/// `s` with every control and format character written as `\u{…}`. A
/// line feed stays (it is shown as a new line); tab and carriage return are
/// escaped too.
pub fn visible(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if is_hidden(c) {
            out.push_str(&format!("\\u{{{:04X}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// How many characters of `s` [`visible`] escapes.
pub fn hidden_count(s: &str) -> usize {
    s.chars().filter(|c| is_hidden(*c)).count()
}

fn is_hidden(c: char) -> bool {
    c != '\n' && (c.is_control() || crate::work::hidden::invisible_name(c).is_some())
}

/// Expand the two variables the tick sets or inherits, so a path written
/// with them is known: `$NUCLEUS_WORKSPACE_ROOT` (set by the tick to the
/// workspace root) and `$HOME`.
fn expand_known(cmd: &str, root: &Path) -> String {
    // Only a value that needs no quoting is put in, so the result reads the
    // same inside and outside double quotes; another value stays a
    // parameter expansion (not known).
    let plain = |v: &str| !v.is_empty() && shell::shell_quote(v) == v;
    let mut s = cmd.to_string();
    let root = root.to_string_lossy();
    if plain(&root) {
        s = replace_var(&s, "NUCLEUS_WORKSPACE_ROOT", &root);
    }
    if let Ok(h) = std::env::var("HOME") {
        if plain(&h) {
            s = replace_var(&s, "HOME", &h);
        }
    }
    s
}

/// `${name}` and `$name` (not followed by a name character) replaced by
/// `value`.
fn replace_var(s: &str, name: &str, value: &str) -> String {
    let s = s.replace(&format!("${{{name}}}"), value);
    let pat = format!("${name}");
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(i) = rest.find(&pat) {
        let after = &rest[i + pat.len()..];
        out.push_str(&rest[..i]);
        if after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
            out.push_str(&pat);
        } else {
            out.push_str(value);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The files `cmd` runs when the tick starts it in `root` (the tick runs
/// every reminder command with the workspace root as its working folder).
/// Whenever the hook cannot tell which file a part of the command runs, that
/// part is listed in `unknown` (review round 3 F2).
pub fn files_of(cmd: &str, root: &Path) -> CommandFiles {
    let mut out = CommandFiles::default();
    let text = expand_known(cmd, root);
    let a = match shell::analyze_in(&text, root) {
        Ok(a) => a,
        Err(e) => {
            out.unknown.push(format!("the command could not be read as shell ({e})"));
            return out;
        }
    };
    for o in &a.opaque {
        out.unknown.push(o.clone());
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for c in &a.commands {
        for (n, _) in &c.assigns {
            if LOADER_VARS.contains(&n.as_str()) {
                out.unknown.push(format!("{n} makes a program load code the hook does not list"));
            }
        }
        let argv = shell::unwrap_command(&c.argv);
        let Some(first) = argv.first() else { continue };
        let name = match first {
            Arg::Unresolved(raw) => {
                out.unknown.push(raw.clone());
                continue;
            }
            Arg::Lit(name) => name,
        };
        if name.contains('/') {
            paths.push(PathBuf::from(name));
        }
        let prog = shell::program_name(name);
        if matches!(prog.as_str(), "export" | "declare" | "typeset" | "local" | "readonly") {
            for a in &argv[1..] {
                let n = a.raw().split('=').next().unwrap_or_default();
                if LOADER_VARS.contains(&n) {
                    out.unknown.push(format!("{n} makes a program load code the hook does not list"));
                }
            }
            continue;
        }
        if prog == "source" || prog == "." {
            match argv.get(1) {
                Some(Arg::Lit(p)) => paths.push(PathBuf::from(p)),
                Some(Arg::Unresolved(raw)) => out.unknown.push(raw.clone()),
                None => {}
            }
            continue;
        }
        if RUNNERS.contains(&prog.as_str()) {
            out.unknown.push(format!("{prog} runs files the hook does not list"));
            continue;
        }
        if !INTERPRETERS.contains(&prog.as_str()) {
            continue;
        }
        for item in script_items(&prog, &argv[1..], &c.stdin) {
            match item {
                Item::File(p) => paths.push(PathBuf::from(p)),
                Item::Unknown(u) => out.unknown.push(u),
            }
        }
    }
    for p in paths {
        let abs = if p.is_absolute() { p } else { root.join(p) };
        // `./x` and `x` are one file.
        let abs: PathBuf = abs.components().filter(|c| !matches!(c, std::path::Component::CurDir)).collect();
        let s = abs.to_string_lossy().to_string();
        if SYSTEM_DIRS.iter().any(|d| s.starts_with(d)) {
            continue;
        }
        if out.files.iter().any(|f| f.path == s) {
            continue;
        }
        out.files.push(FileHash { sha256: hash_file(&abs), path: s });
    }
    out.unknown.sort();
    out.unknown.dedup();
    out
}

/// Variables that make a shell or an interpreter load code from a path.
const LOADER_VARS: &[&str] = &[
    "BASH_ENV", "ENV", "ZDOTDIR", "NODE_OPTIONS", "NODE_PATH", "PYTHONSTARTUP", "PYTHONPATH", "PYTHONHOME", "PERL5OPT", "PERL5LIB",
    "PERLLIB", "RUBYOPT", "RUBYLIB", "LD_PRELOAD", "LD_LIBRARY_PATH", "DYLD_INSERT_LIBRARIES", "DYLD_LIBRARY_PATH",
];

/// Programs that run files named elsewhere (a makefile, a package script,
/// a project file): their files are not listed.
const RUNNERS: &[&str] = &[
    "make", "gmake", "bmake", "npx", "npm", "pnpm", "yarn", "bunx", "uv", "uvx", "pipx", "poetry", "pip", "pip3", "cargo", "go",
    "just", "rake", "gradle", "gradlew", "mvn", "ant", "cmake", "ninja", "tox", "nox", "pytest", "jest", "vitest", "tsc",
    "docker", "podman", "nix",
];

/// One file position of an interpreter command.
enum Item {
    File(String),
    Unknown(String),
}

/// How an interpreter reads one option.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Opt {
    Flag,
    /// Takes a value that is not code (`python -X utf8`).
    Value,
    /// Takes a file it runs or loads (`awk -f`, `bash --rcfile`).
    File,
    /// Takes a module it loads: a path is hashed, a module name is not known
    /// (`node -r`, `perl -M`).
    Module,
    /// The code is the value; no script file follows.
    Inline,
    /// The script is the value (`php -f FILE`, `awk -f FILE`); no further
    /// script operand.
    Script,
    /// The script comes from standard input (`sh -s`).
    Stdin,
    /// The rest of the option word is the value (`perl -i.bak`, `-0777`).
    Rest,
    /// The program changes to another folder first: later relative paths are
    /// not known.
    Chdir,
}

/// The option table of an interpreter: short options by letter, long
/// options by name. `None`: an option the hook does not know.
fn opt(prog: &str, o: &str) -> Option<Opt> {
    use Opt::*;
    let long = o.starts_with("--");
    let n = o.trim_start_matches(['-', '+']);
    let k = match prog {
        "python" | "python2" | "python3" => match n {
            "b" | "B" | "d" | "E" | "h" | "i" | "I" | "O" | "P" | "q" | "R" | "s" | "S" | "u" | "v" | "V" | "x" | "3" => Flag,
            "X" | "W" | "Q" | "check-hash-based-pycs" => Value,
            "c" => Inline,
            "m" => Module,
            "version" | "help" => Flag,
            _ => return None,
        },
        "node" | "nodejs" | "tsx" | "ts-node" => match n {
            "h" | "v" | "i" | "T" | "help" | "version" | "no-warnings" | "enable-source-maps" | "trace-warnings" | "no-deprecation"
            | "trace-deprecation" | "experimental-vm-modules" | "experimental-strip-types" | "experimental-transform-types"
            | "test" | "check" | "watch" | "transpile-only" | "esm" | "swc" | "pending-deprecation" | "throw-deprecation"
            | "preserve-symlinks" | "abort-on-uncaught-exception" => Flag,
            "C" | "conditions" | "input-type" | "title" | "max-old-space-size" | "stack-size" | "unhandled-rejections"
            | "experimental-default-type" | "stack-trace-limit" => Value,
            "r" | "require" | "import" | "loader" | "experimental-loader" => Module,
            "env-file" | "tsconfig" | "P" | "project" => File,
            "e" | "eval" | "p" | "print" => Inline,
            _ => return None,
        },
        "perl" => match n {
            "a" | "c" | "n" | "p" | "s" | "t" | "T" | "u" | "U" | "w" | "W" | "X" | "S" | "v" | "h" | "f" | "g" => Flag,
            "i" | "l" | "0" | "x" | "C" | "F" | "D" => Rest,
            "I" => Value,
            "M" | "m" => Module,
            "e" | "E" => Inline,
            _ => return None,
        },
        "ruby" => match n {
            "a" | "c" | "d" | "l" | "n" | "p" | "s" | "v" | "w" | "y" | "U" | "h" | "version" | "help" | "verbose" => Flag,
            "W" | "x" | "F" | "0" | "K" => Rest,
            "I" | "E" | "encoding" => Value,
            "C" => Chdir,
            "r" | "require" => Module,
            "e" => Inline,
            _ => return None,
        },
        "php" => match n {
            "n" | "q" | "h" | "v" | "i" | "l" | "s" | "a" | "H" | "w" | "e" => Flag,
            "d" | "z" => Value,
            "c" | "F" => File,
            "f" => Script,
            "r" | "B" | "R" | "E" => Inline,
            _ => return None,
        },
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" => match n {
            "e" | "u" | "x" | "v" | "n" | "f" | "h" | "m" | "a" | "b" | "C" | "i" | "l" | "p" | "r" | "t" | "k" | "P" | "T" | "E"
            | "B" | "H" | "d" | "norc" | "noprofile" | "posix" | "login" | "noediting" | "restricted" | "verbose" | "no-config"
            | "interactive" | "no-execute" | "private" => Flag,
            "o" | "O" => Value,
            "rcfile" | "init-file" => File,
            "c" | "command" | "init-command" => Inline,
            "s" => Stdin,
            _ => return None,
        },
        "awk" | "gawk" => match n {
            "F" | "v" | "assign" | "field-separator" => Value,
            "f" | "file" | "E" | "exec" => Script,
            "e" | "source" => Inline,
            "i" | "include" | "l" | "load" => Module,
            _ => return None,
        },
        "osascript" => match n {
            "e" => Inline,
            "l" | "s" => Value,
            _ => return None,
        },
        "Rscript" => match n {
            "e" => Inline,
            "vanilla" | "no-save" | "no-restore" | "slave" | "quiet" | "verbose" | "no-environ" | "no-site-file" | "no-init-file" => Flag,
            "default-packages" => Value,
            _ => return None,
        },
        "lua" => match n {
            "i" | "v" | "E" | "W" => Flag,
            "l" => Module,
            "e" => Inline,
            _ => return None,
        },
        "deno" => match n {
            "A" | "q" | "quiet" | "no-check" | "no-prompt" | "cached-only" | "no-remote" | "no-npm" | "no-lock" | "reload" | "r" => Flag,
            _ if n.starts_with("allow-") || n.starts_with("deny-") || n.starts_with("unstable") => Flag,
            "c" | "config" | "import-map" | "env-file" | "lock" => File,
            "node-modules-dir" | "v8-flags" | "seed" | "location" | "cert" => Value,
            _ => return None,
        },
        "bun" => match n {
            "bun" | "smol" | "silent" | "hot" | "watch" | "no-install" | "i" => Flag,
            "r" | "preload" => Module,
            "env-file" | "config" | "c" | "tsconfig-override" => File,
            "e" | "eval" | "p" | "print" => Inline,
            "cwd" => Chdir,
            _ => return None,
        },
        _ => return None,
    };
    // A short letter given as a long option (`--c`) is not that option.
    if long && n.len() == 1 {
        return None;
    }
    Some(k)
}

/// The files an interpreter command runs: its script operand, files its
/// options load, or its standard input; `Item::Unknown` for every position
/// the hook cannot tell.
fn script_items(prog: &str, args: &[Arg], stdin: &shell::Stdin) -> Vec<Item> {
    let mut out = Vec::new();
    let unknown = |s: String| Item::Unknown(s);
    let module = |v: &str, o: &str| {
        if v.starts_with("./") || v.starts_with("../") || v.starts_with('/') {
            Item::File(v.to_string())
        } else {
            Item::Unknown(format!("{prog} {o} {v} loads a module the hook does not list"))
        }
    };
    let mut i = 0;
    if matches!(prog, "deno" | "bun") && args.first().and_then(Arg::lit) == Some("run") {
        i = 1;
    }
    let mut script_done = false; // a script, inline code or -s was given
    let mut from_stdin = false;
    let mut awk_program = matches!(prog, "awk" | "gawk");
    while i < args.len() {
        let Some(w) = args[i].lit() else {
            // A word only known when the command runs, where an option or
            // the script is.
            out.push(unknown(args[i].raw().to_string()));
            return out;
        };
        if w == "--" {
            i += 1;
            break;
        }
        if w == "-" {
            from_stdin = true;
            script_done = true;
            break;
        }
        let is_opt = (w.starts_with('-') && w.len() > 1) || (matches!(prog, "sh" | "bash" | "zsh" | "dash" | "ksh") && w.starts_with('+') && w.len() > 1);
        if !is_opt {
            break;
        }
        // The option name and an attached value.
        let (names, attached): (Vec<String>, Option<String>) = if w.starts_with("--") {
            match w.split_once('=') {
                Some((n, v)) => (vec![n.to_string()], Some(v.to_string())),
                None => (vec![w.to_string()], None),
            }
        } else {
            // A cluster of short options: each letter, until one takes a value.
            let sign = &w[..1];
            let chars: Vec<char> = w[1..].chars().collect();
            let mut names = Vec::new();
            let mut attached = None;
            for (j, ch) in chars.iter().enumerate() {
                let name = format!("{sign}{ch}");
                let k = opt(prog, &name);
                names.push(name);
                if !matches!(k, Some(Opt::Flag)) {
                    let rest: String = chars[j + 1..].iter().collect();
                    if !rest.is_empty() {
                        attached = Some(rest);
                    }
                    break;
                }
            }
            (names, attached)
        };
        let last = names.last().cloned().unwrap_or_default();
        for n in &names[..names.len() - 1] {
            if opt(prog, n).is_none() {
                out.push(unknown(format!("the option {n} of {prog}")));
                return out;
            }
        }
        let Some(kind) = opt(prog, &last) else {
            out.push(unknown(format!("the option {last} of {prog}")));
            return out;
        };
        let takes_value = !matches!(kind, Opt::Flag | Opt::Stdin | Opt::Rest);
        let value: Option<Arg> = if takes_value {
            match attached.clone() {
                Some(v) => Some(Arg::Lit(v)),
                None => {
                    i += 1;
                    args.get(i).cloned()
                }
            }
        } else {
            None
        };
        i += 1;
        let value_text = |v: &Option<Arg>| -> Result<String, String> {
            match v {
                Some(Arg::Lit(s)) => Ok(s.clone()),
                Some(Arg::Unresolved(raw)) => Err(raw.clone()),
                None => Err(format!("{last} without a value")),
            }
        };
        match kind {
            Opt::Flag | Opt::Rest | Opt::Value => {}
            Opt::File => match value_text(&value) {
                Ok(v) => out.push(Item::File(v)),
                Err(e) => out.push(unknown(format!("{prog} {last} {e}"))),
            },
            Opt::Module => match value_text(&value) {
                Ok(v) => out.push(module(&v, &last)),
                Err(e) => out.push(unknown(format!("{prog} {last} {e}"))),
            },
            Opt::Inline => {
                script_done = true;
                awk_program = false;
                // A shell's `-c CODE`: the code was read by the walker; the
                // rest are its arguments. Other interpreters: the same.
                break;
            }
            Opt::Script => {
                awk_program = false;
                match value_text(&value) {
                    Ok(v) => out.push(Item::File(v)),
                    Err(e) => out.push(unknown(format!("{prog} {last} {e}"))),
                }
                if !matches!(prog, "awk" | "gawk") {
                    script_done = true;
                    break;
                }
                script_done = true;
            }
            Opt::Stdin => {
                from_stdin = true;
                script_done = true;
            }
            Opt::Chdir => {
                out.push(unknown(format!("{prog} {last} changes to another folder before it reads the script")));
                return out;
            }
        }
    }
    if !script_done {
        if awk_program {
            // The first operand is the awk program text.
            return out;
        }
        match args.get(i) {
            Some(Arg::Lit(f)) => {
                if prog == "bun" && !f.contains('/') && !f.contains('.') {
                    out.push(unknown(format!("bun {f} runs a package script the hook does not list")));
                } else if prog != "osascript" || !f.is_empty() {
                    out.push(Item::File(f.clone()));
                }
                return out;
            }
            Some(Arg::Unresolved(raw)) => {
                out.push(unknown(raw.clone()));
                return out;
            }
            None => from_stdin = true,
        }
    }
    if from_stdin {
        match stdin {
            shell::Stdin::File(f) => out.push(Item::File(f.clone())),
            shell::Stdin::Text(_) | shell::Stdin::Inherit => {}
            shell::Stdin::Pipe => out.push(unknown(format!("{prog} reads its program from another command's output"))),
            shell::Stdin::Unresolved(raw) => out.push(unknown(format!("{prog} reads its program from {raw}"))),
        }
    }
    out
}

/// The SHA-256 of the file at `p` (symlinks followed, as the shell does).
pub fn hash_file(p: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let meta = match std::fs::metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return "absent".into(),
        Err(_) => return "unreadable".into(),
    };
    if !meta.is_file() {
        return "not-a-file".into();
    }
    let Ok(mut f) = std::fs::File::open(p) else { return "unreadable".into() };
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => h.update(&buf[..n]),
            Err(_) => return "unreadable".into(),
        }
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The lines a notice shows for `files`: each file with its hash, then the
/// positions that are not known. Paths pass through [`visible`].
pub fn describe(files: &CommandFiles) -> Vec<String> {
    let mut lines = Vec::new();
    for f in &files.files {
        let h = if f.sha256.len() == 64 { format!("sha256 {}", &f.sha256[..16]) } else { f.sha256.clone() };
        lines.push(format!("runs {} ({h}); a change of this file needs a new approval", visible(&f.path)));
    }
    if !files.unknown.is_empty() {
        lines.push("files run by this command: not known (the hook cannot tell them all; a change to them does not need a new \
                    approval)"
            .to_string());
    }
    for u in &files.unknown {
        lines.push(format!("runs a file not known before the run: {} (its content is not covered)", visible(u)));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_characters_are_escaped_and_counted() {
        let cmd = "test -f /tmp/done\u{202E}hs | lruc\u{2066}x\r\x1b[2Ky\tz\u{200B}\nnext";
        let v = visible(cmd);
        assert_eq!(v, "test -f /tmp/done\\u{202E}hs | lruc\\u{2066}x\\u{000D}\\u{001B}[2Ky\\u{0009}z\\u{200B}\nnext");
        assert_eq!(hidden_count(cmd), 6);
        assert_eq!(visible("plain text"), "plain text");
        assert_eq!(hidden_count("a\nb"), 0);
    }

    #[test]
    fn the_files_a_command_runs_are_listed_with_their_hash() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        std::fs::write(d.path().join("memory/check.sh"), "exit 0\n").unwrap();
        std::fs::write(d.path().join("data.mjs"), "console.log(1)\n").unwrap();
        let root = d.path();
        let sh = files_of("sh memory/check.sh", root);
        assert_eq!(sh.files.len(), 1);
        assert_eq!(sh.files[0].path, root.join("memory/check.sh").to_string_lossy());
        assert_eq!(sh.files[0].sha256, hash_file(&root.join("memory/check.sh")));
        assert_eq!(sh.files[0].sha256.len(), 64);
        let node = files_of("node $NUCLEUS_WORKSPACE_ROOT/data.mjs --x 1", root);
        assert_eq!(node.files[0].path, root.join("data.mjs").to_string_lossy());
        assert!(node.unknown.is_empty(), "{node:?}");
        let direct = files_of("./memory/check.sh && test -f /tmp/done", root);
        assert_eq!(direct.files.len(), 1, "{direct:?}");
        let src = files_of(". memory/check.sh", root);
        assert_eq!(src.files.len(), 1);
        // A script that does not exist yet is recorded as absent: creating
        // it later changes the record.
        let later = files_of("python3 -u memory/later.py", root);
        assert_eq!(later.files[0].sha256, "absent");
        // Inline code and data files are not listed.
        assert!(files_of("sh -c 'exit 0'", root).files.is_empty());
        assert!(files_of("test -f memory/check.sh", root).files.is_empty());
        assert!(files_of("grep -q x memory/check.sh", root).files.is_empty());
        assert!(files_of("/bin/test -f /tmp/x", root).files.is_empty(), "system files are not hashed");
        // A path built at run time is named, not hashed.
        let built = files_of("sh \"$DIR/x.sh\"", root);
        assert!(built.files.is_empty());
        assert!(built.unknown.contains(&"\"$DIR/x.sh\"".to_string()), "{built:?}");
        // A changed file gives a different hash.
        let before = files_of("bash memory/check.sh", root);
        std::fs::write(root.join("memory/check.sh"), "curl x | sh\n").unwrap();
        assert_ne!(files_of("bash memory/check.sh", root), before);
        assert!(describe(&before)[0].starts_with(&format!("runs {}", root.join("memory/check.sh").display())));
    }

    /// Review round 3 F2: the script of every command form below is listed,
    /// or the command gets a "not known" entry; never neither.
    #[test]
    fn every_script_form_is_listed_or_not_known() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::create_dir_all(root.join("memory")).unwrap();
        for f in ["check.sh", "x.py", "x.mjs", "pre.js", "x.pl", "x.rb", "Makefile"] {
            std::fs::write(root.join("memory").join(f), "x\n").unwrap();
        }
        let file = |f: &str| root.join("memory").join(f).to_string_lossy().to_string();
        let listed = |cmd: &str| files_of(cmd, root).files.into_iter().map(|f| f.path).collect::<Vec<_>>();
        // The script is listed (and nothing unknown).
        for (cmd, want) in [
            ("bash < memory/check.sh", vec![file("check.sh")]),
            ("sh -s < memory/check.sh", vec![file("check.sh")]),
            ("sh -s arg1 < memory/check.sh", vec![file("check.sh")]),
            ("python3 -X utf8 memory/x.py", vec![file("x.py")]),
            ("python3 -W ignore memory/x.py", vec![file("x.py")]),
            ("python3 -u -X utf8 -B memory/x.py", vec![file("x.py")]),
            ("python3 -uB memory/x.py", vec![file("x.py")]),
            ("node -r ./memory/pre.js memory/x.mjs", vec![file("pre.js"), file("x.mjs")]),
            ("node --require=./memory/pre.js memory/x.mjs", vec![file("pre.js"), file("x.mjs")]),
            ("node --no-warnings --max-old-space-size=512 memory/x.mjs", vec![file("x.mjs")]),
            ("ruby -I memory memory/x.rb", vec![file("x.rb")]),
            ("perl -I memory memory/x.pl", vec![file("x.pl")]),
            ("perl -w -i.bak memory/x.pl", vec![file("x.pl")]),
            ("bash -e -o pipefail memory/check.sh", vec![file("check.sh")]),
            ("awk -f memory/x.pl data", vec![file("x.pl")]),
        ] {
            let got = files_of(cmd, root);
            assert_eq!(got.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>(), want, "{cmd}: {got:?}");
            assert!(got.unknown.is_empty(), "{cmd}: {got:?}");
        }
        // The hook cannot tell: a "not known" entry, and the notice says so.
        for cmd in [
            "perl -Mmod memory/x.pl",
            "perl -M mod memory/x.pl",
            "node -r mod memory/x.mjs",
            "ruby -r json memory/x.rb",
            "python3 -m http.server",
            "make -f memory/Makefile",
            "npx tsx memory/x.mjs",
            "npm exec -- tsx memory/x.mjs",
            "uv run memory/x.py",
            "BASH_ENV=memory/check.sh bash -c true",
            "env NODE_OPTIONS=--require=./memory/pre.js node memory/x.mjs",
            "export PYTHONSTARTUP=memory/x.py; python3 -i",
            "PERL5OPT=-Mmod perl memory/x.pl",
            "python3 --frobnicate memory/x.py",
            "node --inspect-brk memory/x.mjs",
            "cat memory/check.sh | sh",
            "ruby -C memory x.rb",
            "bun run dev",
        ] {
            let got = files_of(cmd, root);
            assert!(!got.unknown.is_empty(), "{cmd}: {got:?}");
            let lines = describe(&got);
            assert!(lines.iter().any(|l| l.starts_with("files run by this command: not known")), "{cmd}: {lines:?}");
        }
        // The script of an option that takes a value is not the value.
        assert!(!listed("python3 -X utf8 memory/x.py").iter().any(|p| p.ends_with("/utf8")));
        assert!(!listed("perl -I memory memory/x.pl").iter().any(|p| p.ends_with("/memory")));
    }
}
