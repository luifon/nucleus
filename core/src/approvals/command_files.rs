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

/// Options of an interpreter after which the code is inline (no script
/// file).
const INLINE_CODE: &[&str] = &["-c", "-e", "-r", "-E", "--eval", "-p", "--print", "-m"];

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
        let argv = shell::unwrap_command(&c.argv);
        let Some(first) = argv.first() else { continue };
        let script_word = match first {
            Arg::Unresolved(raw) => {
                out.unknown.push(raw.clone());
                continue;
            }
            Arg::Lit(name) => {
                if name.contains('/') {
                    paths.push(PathBuf::from(name));
                }
                let prog = shell::program_name(name);
                if prog == "source" || prog == "." {
                    argv.get(1)
                } else if INTERPRETERS.contains(&prog.as_str()) {
                    script_operand(&prog, &argv[1..])
                } else {
                    None
                }
            }
        };
        match script_word {
            Some(Arg::Lit(p)) => paths.push(PathBuf::from(p)),
            Some(Arg::Unresolved(raw)) => out.unknown.push(raw.clone()),
            None => {}
        }
    }
    for p in paths {
        let abs = if p.is_absolute() { p } else { root.join(p) };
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

/// The script operand of an interpreter's arguments: the first operand,
/// unless an option gives inline code first. `deno run`, `bun run` and
/// `awk -f FILE` are read too.
fn script_operand<'a>(prog: &str, args: &'a [Arg]) -> Option<&'a Arg> {
    let mut i = 0;
    if matches!(prog, "deno" | "bun") && args.first().and_then(Arg::lit) == Some("run") {
        i = 1;
    }
    while let Some(a) = args.get(i) {
        let Some(w) = a.lit() else { return Some(a) };
        if matches!(prog, "awk" | "gawk") {
            if w == "-f" {
                return args.get(i + 1);
            }
            if w.starts_with('-') {
                i += 1;
                continue;
            }
            return None; // inline program text
        }
        if INLINE_CODE.contains(&w) || (w.starts_with("--eval=") || w.starts_with("--print=")) {
            return None;
        }
        if w == "--" {
            return args.get(i + 1);
        }
        if w.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(a);
    }
    None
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
}
