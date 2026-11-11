//! Reading a Bash tool command with the bash grammar (brush-parser, the
//! parser the delete guard of ADR-041 uses), for the approval hook.
//!
//! [`analyze`] lists every simple command the text would run: in lists,
//! pipelines, subshells, groups, loops, conditionals, function bodies,
//! command substitutions and process substitutions. For each it gives the
//! arguments as the shell would pass them when they can be known before the
//! command runs (quotes, escapes, `~`), or marks them unresolved
//! (parameter expansions, command substitutions, arithmetic, unquoted
//! globs), and says where its standard input comes from. Code that runs
//! other code is read the same way, nested: `eval` and `sh|bash|zsh|dash -c`
//! with literal code, `env -S`, `ssh HOST CMD`, `tmux new-session|new-window|
//! split-window|respawn-pane|run-shell CMD`, `script -c`, `flock -c`,
//! `watch`, `su -c`, `at`/`batch` scripts, shell script files run with
//! `bash FILE`, `source FILE` or `. FILE`, the commands of `find -exec` and
//! `xargs`. Interpreter code (`python -c`, `perl -e`, `node -e`, `ruby -e`,
//! `php -r`, `osascript … do shell script`, and their script files) is not a
//! shell: it is scanned for git and mail use ([`Analysis::interpreted`]).
//! Nothing is executed.

use brush_parser::ast;
use brush_parser::word::{self, TildeExpr, WordPiece, WordPieceWithSource};

/// One argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Arg {
    /// Known before the command runs.
    Lit(String),
    /// Depends on something that happens when it runs; the raw word.
    Unresolved(String),
}

impl Arg {
    pub fn lit(&self) -> Option<&str> {
        match self {
            Arg::Lit(s) => Some(s),
            Arg::Unresolved(_) => None,
        }
    }

    pub fn raw(&self) -> &str {
        match self {
            Arg::Lit(s) | Arg::Unresolved(s) => s,
        }
    }
}

/// Where a command's standard input comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stdin {
    /// The caller's input (nothing a Bash tool call can supply).
    Inherit,
    /// An earlier stage of the same pipeline.
    Pipe,
    /// `< file` (the path as written, resolved).
    File(String),
    /// A heredoc or here-string with literal text.
    Text(String),
    /// A heredoc, here-string or redirection the hook cannot read before the
    /// command runs.
    Unresolved(String),
}

/// One simple command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimpleCmd {
    /// argv, assignments removed.
    pub argv: Vec<Arg>,
    pub stdin: Stdin,
    /// Nested inside `eval`, `sh -c` or a substitution (its text was parsed
    /// separately).
    pub nested: bool,
    /// Variable assignments before the command (`NAME=value git push`), and
    /// those of an `env` wrapper.
    pub assigns: Vec<(String, Arg)>,
    /// Targets of output redirections (`> f`, `>> f`, `<> f`).
    pub writes: Vec<Arg>,
    /// Redirections other than the one that sets standard input, as written.
    pub other_redirects: Vec<String>,
}

/// Everything [`analyze`] found.
#[derive(Debug, Clone, Default)]
pub struct Analysis {
    pub commands: Vec<SimpleCmd>,
    /// Code the hook cannot read: `eval` or `sh -c` with non-literal code.
    /// One line per case.
    pub opaque: Vec<String>,
    /// Interpreter code that uses git or mail (`python -c`, a Perl script
    /// file, `osascript … do shell script`): one line per case.
    pub interpreted: Vec<String>,
    /// The whole text is one simple command (no list, pipeline, compound
    /// command, substitution or nested code).
    pub single: bool,
}

const MAX_DEPTH: usize = 6;

/// Parse `command` and list its simple commands. Script files are read
/// relative to the current folder.
pub fn analyze(command: &str) -> Result<Analysis, String> {
    analyze_in(command, Path::new("."))
}

/// [`analyze`] with the folder script files are read from.
pub fn analyze_in(command: &str, cwd: &Path) -> Result<Analysis, String> {
    let mut a = Analysis::default();
    let top = walk_text(command, 0, false, cwd, &mut a)?;
    a.single = top && a.commands.len() == 1 && !a.commands[0].nested && a.opaque.is_empty() && a.interpreted.is_empty();
    Ok(a)
}

use std::path::{Path, PathBuf};

/// Script files larger than this are not read (opaque).
const MAX_SCRIPT_BYTES: u64 = 1024 * 1024;

fn options() -> brush_parser::ParserOptions {
    brush_parser::ParserOptions::default()
}

/// Returns whether the text is one simple command at the top level.
fn walk_text(text: &str, depth: usize, nested: bool, cwd: &Path, a: &mut Analysis) -> Result<bool, String> {
    if depth > MAX_DEPTH {
        a.opaque.push("commands nested too deeply".into());
        return Ok(false);
    }
    let mut p = brush_parser::Parser::new(std::io::BufReader::new(text.as_bytes()), &options());
    let program = p.parse_program().map_err(|e| e.to_string())?;
    let single = program.complete_commands.len() == 1 && {
        let l = &program.complete_commands[0].0;
        l.len() == 1
            && !matches!(l[0].1, ast::SeparatorOperator::Async)
            && l[0].0.additional.is_empty()
            && l[0].0.first.seq.len() == 1
            && matches!(l[0].0.first.seq[0], ast::Command::Simple(_))
    };
    let mut w = Walker { a, depth, nested, cwd: cwd.to_path_buf() };
    for cc in &program.complete_commands {
        w.list(cc);
    }
    Ok(single)
}

struct Walker<'a> {
    a: &'a mut Analysis,
    depth: usize,
    nested: bool,
    cwd: PathBuf,
}

impl Walker<'_> {
    fn list(&mut self, l: &ast::CompoundList) {
        for ast::CompoundListItem(ao, _) in &l.0 {
            self.pipeline(&ao.first);
            for more in &ao.additional {
                match more {
                    ast::AndOr::And(p) | ast::AndOr::Or(p) => self.pipeline(p),
                }
            }
        }
    }

    fn pipeline(&mut self, p: &ast::Pipeline) {
        for (i, c) in p.seq.iter().enumerate() {
            let stdin = if i == 0 { Stdin::Inherit } else { Stdin::Pipe };
            self.command(c, stdin);
        }
    }

    fn command(&mut self, c: &ast::Command, stdin: Stdin) {
        match c {
            ast::Command::Simple(s) => self.simple(s, stdin),
            ast::Command::Compound(cc, redirects) => {
                let inner = match redirects.as_ref().and_then(|r| self.stdin_of(&r.0)) {
                    Some(s) => s,
                    None => stdin,
                };
                self.compound(cc, inner);
            }
            ast::Command::Function(f) => self.compound(&f.body.0, Stdin::Inherit),
            ast::Command::ExtendedTest(_, _) => {}
        }
    }

    fn compound(&mut self, c: &ast::CompoundCommand, _stdin: Stdin) {
        match c {
            ast::CompoundCommand::BraceGroup(b) => self.list(&b.list),
            ast::CompoundCommand::Subshell(s) => self.list(&s.list),
            ast::CompoundCommand::ForClause(f) => {
                for w in f.values.iter().flatten() {
                    self.substitutions_in(&w.value);
                }
                self.list(&f.body.list);
            }
            ast::CompoundCommand::ArithmeticForClause(f) => self.list(&f.body.list),
            ast::CompoundCommand::CaseClause(cc) => {
                self.substitutions_in(&cc.value.value);
                for item in &cc.cases {
                    if let Some(l) = &item.cmd {
                        self.list(l);
                    }
                }
            }
            ast::CompoundCommand::IfClause(i) => {
                self.list(&i.condition);
                self.list(&i.then);
                for e in i.elses.iter().flatten() {
                    if let Some(c) = &e.condition {
                        self.list(c);
                    }
                    self.list(&e.body);
                }
            }
            ast::CompoundCommand::WhileClause(w) | ast::CompoundCommand::UntilClause(w) => {
                self.list(&w.0);
                self.list(&w.1.list);
            }
            ast::CompoundCommand::Coprocess(c) => self.command(&c.body, Stdin::Inherit),
            ast::CompoundCommand::Arithmetic(_) => {}
        }
    }

    /// Commands run inside a word (command substitutions) are walked too.
    fn substitutions_in(&mut self, raw: &str) {
        let Ok(pieces) = word::parse(raw, &options()) else {
            return;
        };
        let mut subs = Vec::new();
        collect_substitutions(&pieces, &mut subs);
        for s in subs {
            self.nested_text(&s, "a command substitution");
        }
    }

    fn nested_text(&mut self, text: &str, what: &str) {
        if let Err(e) = walk_text(text, self.depth + 1, true, &self.cwd.clone(), self.a) {
            self.a.opaque.push(format!("{what} that does not parse: {e}"));
        }
    }

    /// A shell script file run by `bash FILE`, `source FILE` or `. FILE`.
    fn script_file(&mut self, arg: &Arg, what: &str) {
        let Some(p) = arg.lit() else {
            self.a.opaque.push(format!("{what} whose file is only known when it runs"));
            return;
        };
        match read_script(&self.cwd, p) {
            Some(text) => self.nested_text(&text, what),
            None => self.a.opaque.push(format!("{what} {p:?} that the hook cannot read")),
        }
    }

    /// Interpreter code: scanned, not parsed.
    fn interpreter_code(&mut self, prog: &str, code: &str) {
        if let Some(why) = scan_interpreted(code) {
            self.a.interpreted.push(format!("{prog} code that {why}"));
        }
    }

    /// The stdin a redirection list sets, if any.
    fn stdin_of(&mut self, items: &[ast::IoRedirect]) -> Option<Stdin> {
        let mut out = None;
        for r in items {
            match r {
                ast::IoRedirect::File(fd, ast::IoFileRedirectKind::Read, target) if fd.unwrap_or(0) == 0 => {
                    out = Some(match target {
                        ast::IoFileRedirectTarget::Filename(w) => {
                            self.substitutions_in(&w.value);
                            match resolve_word(&w.value) {
                                Arg::Lit(p) => Stdin::File(p),
                                Arg::Unresolved(raw) => Stdin::Unresolved(raw),
                            }
                        }
                        ast::IoFileRedirectTarget::ProcessSubstitution(_, sub) => {
                            self.list(&sub.list);
                            Stdin::Unresolved("a process substitution".into())
                        }
                        other => Stdin::Unresolved(other.to_string()),
                    });
                }
                ast::IoRedirect::HereDocument(fd, doc) if fd.unwrap_or(0) == 0 => {
                    out = Some(heredoc_text(doc));
                }
                ast::IoRedirect::HereString(fd, w) if fd.unwrap_or(0) == 0 => {
                    self.substitutions_in(&w.value);
                    out = Some(match resolve_word(&w.value) {
                        Arg::Lit(t) => Stdin::Text(format!("{t}\n")),
                        Arg::Unresolved(raw) => Stdin::Unresolved(raw),
                    });
                }
                ast::IoRedirect::File(_, _, ast::IoFileRedirectTarget::ProcessSubstitution(_, sub)) => {
                    self.list(&sub.list);
                }
                ast::IoRedirect::File(_, _, ast::IoFileRedirectTarget::Filename(w)) => self.substitutions_in(&w.value),
                _ => {}
            }
        }
        out
    }

    fn simple(&mut self, s: &ast::SimpleCommand, stdin: Stdin) {
        let mut argv = Vec::new();
        let mut redirects = Vec::new();
        let mut assigns = Vec::new();
        for item in s.prefix.iter().flat_map(|p| p.0.iter()) {
            match item {
                ast::CommandPrefixOrSuffixItem::IoRedirect(r) => redirects.push(r.clone()),
                ast::CommandPrefixOrSuffixItem::AssignmentWord(a, w) => {
                    self.substitutions_in(&w.value);
                    let name = a.to_string();
                    let (n, v) = name.split_once('=').unwrap_or((name.as_str(), ""));
                    assigns.push((n.to_string(), resolve_word(v)));
                }
                ast::CommandPrefixOrSuffixItem::Word(w) => {
                    self.substitutions_in(&w.value);
                    argv.push(resolve_word(&w.value));
                }
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, sub) => {
                    self.list(&sub.list);
                    argv.push(Arg::Unresolved("<(…)".into()));
                }
            }
        }
        if let Some(w) = &s.word_or_name {
            self.substitutions_in(&w.value);
            argv.push(resolve_word(&w.value));
        }
        for item in s.suffix.iter().flat_map(|p| p.0.iter()) {
            match item {
                ast::CommandPrefixOrSuffixItem::IoRedirect(r) => redirects.push(r.clone()),
                ast::CommandPrefixOrSuffixItem::Word(w) | ast::CommandPrefixOrSuffixItem::AssignmentWord(_, w) => {
                    self.substitutions_in(&w.value);
                    argv.push(resolve_word(&w.value));
                }
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, sub) => {
                    self.list(&sub.list);
                    argv.push(Arg::Unresolved("<(…)".into()));
                }
            }
        }
        let stdin = self.stdin_of(&redirects).unwrap_or(stdin);
        let mut writes = Vec::new();
        let mut other_redirects = Vec::new();
        for r in &redirects {
            match r {
                ast::IoRedirect::File(fd, ast::IoFileRedirectKind::Read, _) if fd.unwrap_or(0) == 0 => {}
                ast::IoRedirect::HereDocument(fd, _) | ast::IoRedirect::HereString(fd, _) if fd.unwrap_or(0) == 0 => {}
                ast::IoRedirect::File(
                    _,
                    ast::IoFileRedirectKind::Write
                    | ast::IoFileRedirectKind::Append
                    | ast::IoFileRedirectKind::Clobber
                    | ast::IoFileRedirectKind::ReadAndWrite,
                    ast::IoFileRedirectTarget::Filename(w),
                ) => {
                    writes.push(resolve_word(&w.value));
                    other_redirects.push(r.to_string());
                }
                other => other_redirects.push(other.to_string()),
            }
        }
        // The `env` wrapper's assignments count like the prefix's.
        let mut rest: &[Arg] = &argv;
        while rest.first().and_then(Arg::lit).is_some_and(|n| program_name(n) == "env") {
            let mut i = 1;
            while let Some(a) = rest.get(i) {
                match a.lit() {
                    Some(l) if l.contains('=') && !l.starts_with('-') => {
                        let (n, v) = l.split_once('=').unwrap_or((l, ""));
                        assigns.push((n.to_string(), Arg::Lit(v.to_string())));
                        i += 1;
                    }
                    Some(l) if l.starts_with('-') => {
                        i += 1;
                        if matches!(l, "-u" | "-C" | "--unset" | "--chdir") {
                            i += 1;
                        }
                    }
                    None if a.raw().contains('=') => {
                        let raw = a.raw();
                        let (n, _) = raw.split_once('=').unwrap_or((raw, ""));
                        assigns.push((n.to_string(), a.clone()));
                        i += 1;
                    }
                    _ => break,
                }
            }
            rest = &rest[i.min(rest.len())..];
        }
        // Code given to `eval`, a shell's `-c` and the other runners runs too.
        self.inner_code(&argv, &stdin);
        let derived = derived_commands(&argv);
        if !argv.is_empty() {
            self.a.commands.push(SimpleCmd { argv, stdin, nested: self.nested, assigns, writes, other_redirects });
        }
        for d in derived {
            self.a.commands.push(SimpleCmd {
                argv: d,
                stdin: Stdin::Pipe,
                nested: true,
                assigns: Vec::new(),
                writes: Vec::new(),
                other_redirects: Vec::new(),
            });
        }
    }

    fn inner_code(&mut self, argv_all: &[Arg], stdin: &Stdin) {
        let argv = unwrap_command(argv_all);
        // `env -S STRING`: the string is split into a command.
        if let Some(i) = argv_all.iter().position(|a| a.lit().is_some_and(|s| s == "-S" || s == "--split-string" || s.starts_with("--split-string=")))
        {
            if argv_all.first().and_then(Arg::lit).is_some_and(|n| program_name(n) == "env") {
                let w = argv_all[i].lit().unwrap_or_default();
                let val = match w.strip_prefix("--split-string=") {
                    Some(v) => Some(Arg::Lit(v.to_string())),
                    None => argv_all.get(i + 1).cloned(),
                };
                let rest: Vec<String> = argv_all.iter().skip(i + 2).map(|a| shell_quote(a.raw())).collect();
                match val {
                    Some(Arg::Lit(code)) => self.nested_text(&format!("{code} {}", rest.join(" ")), "env -S code"),
                    _ => self.a.opaque.push("env -S with code that is only known when it runs".into()),
                }
            }
        }
        let Some(name) = argv.first().and_then(Arg::lit) else { return };
        let prog = program_name(name);
        let lits: Option<Vec<&str>> = argv[1..].iter().map(Arg::lit).collect();
        let joined_rest = |from: usize| -> Option<String> {
            argv.get(from..).map(|r| r.iter().map(|a| a.lit().map(shell_quote)).collect::<Option<Vec<_>>>().map(|v| v.join(" "))).flatten()
        };
        match prog.as_str() {
            "ssh" => {
                // ssh [options] HOST [COMMAND…]: the command runs in a shell.
                let mut i = 1;
                while let Some(a) = argv.get(i).and_then(Arg::lit) {
                    if !a.starts_with('-') {
                        break;
                    }
                    let takes = a.len() == 2 && "BbcDEeFIiJLlmOoPpQRSWw".contains(&a[1..]);
                    i += if takes { 2 } else { 1 };
                }
                if argv.len() > i + 1 {
                    match joined_rest(i + 1) {
                        Some(code) => self.nested_text(&code, "ssh command"),
                        None => self.a.opaque.push("ssh with a command that is only known when it runs".into()),
                    }
                }
                return;
            }
            "tmux" => {
                let sub = argv.iter().skip(1).filter_map(Arg::lit).find(|a| !a.starts_with('-')).unwrap_or("");
                if matches!(
                    sub,
                    "new-session" | "new" | "new-window" | "neww" | "split-window" | "splitw" | "respawn-pane" | "respawnp"
                        | "respawn-window" | "respawnw" | "run-shell" | "run" | "if-shell" | "if" | "display-popup" | "popup"
                ) {
                    // The shell command is the last argument.
                    match argv.last() {
                        Some(Arg::Lit(code)) if code != sub => self.nested_text(code, "tmux command"),
                        Some(Arg::Unresolved(_)) => self.a.opaque.push("tmux with a command that is only known when it runs".into()),
                        _ => {}
                    }
                }
                return;
            }
            "script" | "flock" | "su" | "runuser" => {
                // `-c CODE`, `--command CODE`, or `-c` in a cluster (`-qc`).
                let is_c = |s: &str| s == "--command" || (s.starts_with('-') && !s.starts_with("--") && s.ends_with('c'));
                if let Some(i) = argv.iter().position(|a| a.lit().is_some_and(is_c)) {
                    match argv.get(i + 1) {
                        Some(Arg::Lit(code)) => self.nested_text(code, &format!("{prog} -c code")),
                        _ => self.a.opaque.push(format!("{prog} -c with code that is only known when it runs")),
                    }
                }
                return;
            }
            "watch" => {
                let mut i = 1;
                while let Some(a) = argv.get(i).and_then(Arg::lit) {
                    if !a.starts_with('-') {
                        break;
                    }
                    i += if matches!(a, "-n" | "--interval" | "-d" | "-q") && !a.starts_with("--differences") { 2 } else { 1 };
                }
                match joined_rest(i) {
                    Some(code) if !code.is_empty() => self.nested_text(&code, "watch command"),
                    Some(_) => {}
                    None => self.a.opaque.push("watch with a command that is only known when it runs".into()),
                }
                return;
            }
            "at" | "batch" => {
                if let Some(i) = argv.iter().position(|a| a.lit() == Some("-f")) {
                    if let Some(f) = argv.get(i + 1) {
                        self.script_file(f, "an at job file");
                    }
                    return;
                }
                match stdin {
                    Stdin::Text(t) => self.nested_text(t, "an at job"),
                    Stdin::File(f) => self.script_file(&Arg::Lit(f.clone()), "an at job file"),
                    _ => self.a.opaque.push("an at job whose commands are only known when it runs".into()),
                }
                return;
            }
            "source" | "." => {
                if let Some(f) = argv.get(1) {
                    self.script_file(f, "a sourced script");
                }
                return;
            }
            "python" | "python2" | "python3" | "perl" | "node" | "nodejs" | "ruby" | "php" | "deno" | "bun" | "osascript" | "pwsh"
            | "lua" | "tclsh" | "Rscript" => {
                let flags: &[&str] = match prog.as_str() {
                    "python" | "python2" | "python3" => &["-c"],
                    "perl" | "ruby" | "lua" => &["-e", "-E"],
                    "node" | "nodejs" | "deno" | "bun" => &["-e", "--eval", "-p", "--print", "eval"],
                    "php" => &["-r"],
                    "osascript" => &["-e"],
                    "pwsh" => &["-c", "-Command", "-command"],
                    _ => &["-e"],
                };
                let mut inline = false;
                let mut i = 1;
                while i < argv.len() {
                    let a = argv[i].raw();
                    if flags.contains(&a) {
                        inline = true;
                        match argv.get(i + 1) {
                            Some(Arg::Lit(code)) => self.interpreter_code(&prog, code),
                            Some(Arg::Unresolved(_)) => {
                                self.a.interpreted.push(format!("{prog} code that is only known when it runs"))
                            }
                            None => {}
                        }
                        i += 2;
                        continue;
                    }
                    if !a.starts_with('-') {
                        if !inline && prog != "osascript" {
                            // A script file (or a module name): read and scanned.
                            if let Arg::Lit(f) = &argv[i] {
                                if let Some(text) = read_script(&self.cwd, f) {
                                    self.interpreter_code(&prog, &text);
                                }
                            }
                        }
                        break;
                    }
                    i += 1;
                }
                if !inline && matches!(stdin, Stdin::Text(_)) {
                    if let Stdin::Text(t) = stdin {
                        self.interpreter_code(&prog, t);
                    }
                }
                let _ = &lits;
                return;
            }
            _ => {}
        }
        if prog == "eval" {
            let parts: Option<Vec<&str>> = argv[1..].iter().map(Arg::lit).collect();
            match parts {
                Some(p) => self.nested_text(&p.join(" "), "eval code"),
                None => self.a.opaque.push("eval with code that is only known when it runs".into()),
            }
            return;
        }
        if matches!(prog.as_str(), "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" | "busybox") {
            if let Some(i) = argv.iter().position(|a| a.lit().is_some_and(|s| s.starts_with('-') && !s.starts_with("--") && s.contains('c'))) {
                match argv.get(i + 1) {
                    Some(Arg::Lit(code)) => self.nested_text(code, &format!("{prog} -c code")),
                    Some(Arg::Unresolved(_)) | None => {
                        self.a.opaque.push(format!("{prog} -c with code that is only known when it runs"))
                    }
                }
            } else if let Some(f) = argv.iter().skip(1).find(|a| !a.raw().starts_with('-')) {
                // `bash FILE`: the script file is read like the command.
                self.script_file(f, &format!("a {prog} script"));
            } else {
                match stdin {
                    Stdin::Text(t) => self.nested_text(t, &format!("{prog} input")),
                    Stdin::File(f) => self.script_file(&Arg::Lit(f.clone()), &format!("a {prog} script")),
                    Stdin::Inherit => {}
                    _ => self.a.opaque.push(format!("{prog} reading commands that are only known when it runs")),
                }
            }
        }
    }
}

/// Read a script file named in a command, relative to `cwd`.
fn read_script(cwd: &Path, p: &str) -> Option<String> {
    let path = if Path::new(p).is_absolute() { PathBuf::from(p) } else { cwd.join(p) };
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SCRIPT_BYTES {
        return None;
    }
    String::from_utf8(std::fs::read(&path).ok()?).ok()
}

/// Why interpreter code is in scope (it runs git or sends mail), if it is.
pub fn scan_interpreted(code: &str) -> Option<&'static str> {
    let l = code.to_ascii_lowercase();
    if l.contains("git") && (l.contains("push") || l.contains("send-pack")) {
        return Some("runs git push");
    }
    const MAIL: &[&str] = &["smtplib", "smtp", "sendmail", "msmtp", "mailx", "mutt", "swaks", "nodemailer", "net::smtp", "mail::", "mail("];
    if MAIL.iter().any(|m| l.contains(m)) {
        return Some("sends mail");
    }
    None
}

/// Commands a command runs for each input item: `find -exec CMD ;` and
/// `xargs CMD` (whose input adds arguments the hook cannot read).
fn derived_commands(argv_all: &[Arg]) -> Vec<Vec<Arg>> {
    let argv = unwrap_command(argv_all);
    let Some(prog) = argv.first().and_then(Arg::lit).map(program_name) else { return Vec::new() };
    let mut out = Vec::new();
    match prog.as_str() {
        "find" | "fd" | "fdfind" => {
            let mut i = 1;
            while i < argv.len() {
                let a = argv[i].raw();
                if matches!(a, "-exec" | "-execdir" | "-ok" | "-okdir" | "-x" | "--exec" | "-X" | "--exec-batch") {
                    let mut cmd = Vec::new();
                    i += 1;
                    while i < argv.len() && !matches!(argv[i].raw(), ";" | "+" | "\\;") {
                        let w = &argv[i];
                        cmd.push(if w.raw().contains("{}") { Arg::Unresolved(w.raw().to_string()) } else { w.clone() });
                        i += 1;
                    }
                    if !cmd.is_empty() {
                        out.push(cmd);
                    }
                }
                i += 1;
            }
        }
        "xargs" | "parallel" => {
            let mut i = 1;
            while let Some(a) = argv.get(i).and_then(Arg::lit) {
                if !a.starts_with('-') {
                    break;
                }
                let with_value = matches!(a, "-I" | "-n" | "-P" | "-d" | "-L" | "-s" | "-a" | "-E" | "--arg-file" | "--delimiter" | "-j" | "-S");
                i += if with_value { 2 } else { 1 };
            }
            if i < argv.len() {
                let mut cmd: Vec<Arg> = argv[i..].iter().take_while(|a| a.raw() != ":::").cloned().collect();
                cmd.push(Arg::Unresolved(format!("<{prog} input>")));
                out.push(cmd);
            }
        }
        _ => {}
    }
    out
}

/// `s` quoted for a POSIX shell (left as is when it needs no quotes).
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn heredoc_text(doc: &ast::IoHereDocument) -> Stdin {
    let body = &doc.doc.value;
    if !doc.requires_expansion {
        return Stdin::Text(body.clone());
    }
    match word::parse_heredoc(body, &options()) {
        Ok(pieces) => {
            let mut out = String::new();
            for p in &pieces {
                match &p.piece {
                    WordPiece::Text(t) => out.push_str(t),
                    WordPiece::EscapeSequence(e) => out.push_str(e.strip_prefix('\\').unwrap_or(e)),
                    _ => return Stdin::Unresolved("a heredoc with expansions".into()),
                }
            }
            Stdin::Text(out)
        }
        Err(_) => Stdin::Unresolved("a heredoc that does not parse".into()),
    }
}

fn collect_substitutions(pieces: &[WordPieceWithSource], out: &mut Vec<String>) {
    for p in pieces {
        match &p.piece {
            WordPiece::CommandSubstitution(s) | WordPiece::BackquotedCommandSubstitution(s) => out.push(s.clone()),
            WordPiece::DoubleQuotedSequence(inner) | WordPiece::GettextDoubleQuotedSequence(inner) => {
                collect_substitutions(inner, out)
            }
            _ => {}
        }
    }
}

/// The value of one word when it is known before the command runs.
pub fn resolve_word(raw: &str) -> Arg {
    let Ok(pieces) = word::parse(raw, &options()) else {
        return Arg::Unresolved(raw.to_string());
    };
    let mut out = String::new();
    if resolve_pieces(&pieces, false, &mut out) {
        Arg::Lit(out)
    } else {
        Arg::Unresolved(raw.to_string())
    }
}

fn resolve_pieces(pieces: &[WordPieceWithSource], quoted: bool, out: &mut String) -> bool {
    for p in pieces {
        match &p.piece {
            WordPiece::Text(t) => {
                if !quoted && t.contains(['*', '?', '[', '{']) {
                    return false; // a glob or a brace expansion
                }
                out.push_str(t);
            }
            WordPiece::SingleQuotedText(t) => out.push_str(t),
            WordPiece::EscapeSequence(e) => {
                let c = e.strip_prefix('\\').unwrap_or(e);
                // A backslash-newline is a line continuation.
                if c != "\n" {
                    out.push_str(c);
                }
            }
            WordPiece::DoubleQuotedSequence(inner) | WordPiece::GettextDoubleQuotedSequence(inner) => {
                if !resolve_pieces(inner, true, out) {
                    return false;
                }
            }
            WordPiece::TildeExpansion(TildeExpr::Home) => match std::env::var("HOME") {
                Ok(h) if !h.is_empty() => out.push_str(&h),
                _ => return false,
            },
            _ => return false,
        }
    }
    true
}

/// The program a command name runs: its last path component.
pub fn program_name(name: &str) -> String {
    name.rsplit('/').next().unwrap_or(name).to_string()
}

/// Wrappers that run the rest of their arguments as a command; how many
/// leading options or operands each takes before the command.
pub fn unwrap_command(argv: &[Arg]) -> &[Arg] {
    let mut rest = argv;
    loop {
        let Some(name) = rest.first().and_then(Arg::lit) else { return rest };
        let prog = program_name(name);
        let mut i = 1;
        match prog.as_str() {
            "command" | "exec" | "nohup" | "builtin" | "time" | "caffeinate" | "sudo" | "doas" | "nice" | "stdbuf" | "ionice" | "setsid"
            | "unbuffer" | "chronic" | "chrt" | "taskset" | "torsocks" | "proxychains" | "proxychains4" | "firejail" | "systemd-run"
            | "busybox" | "toybox" | "catchsegv" | "strace" | "ltrace" | "faketime" | "pv" => {
                while rest.get(i).and_then(Arg::lit).is_some_and(|a| a.starts_with('-')) {
                    // `nice -n 5`, `sudo -u x`: an option with a separate value.
                    let opt = rest[i].lit().unwrap_or_default();
                    i += 1;
                    if matches!(opt, "-n" | "-u" | "-g" | "-c" | "-p" | "-o" | "-i" | "-e" | "-w") && rest.get(i).is_some() {
                        i += 1;
                    }
                }
            }
            "env" => {
                while let Some(a) = rest.get(i).and_then(Arg::lit) {
                    if a.starts_with('-') || a.contains('=') {
                        i += 1;
                        if matches!(a, "-S" | "--split-string") {
                            // Read as code by the walker.
                            return &rest[rest.len()..];
                        }
                        if matches!(a, "-u" | "-C") {
                            i += 1;
                        }
                    } else {
                        break;
                    }
                }
            }
            "timeout" => {
                while rest.get(i).and_then(Arg::lit).is_some_and(|a| a.starts_with('-')) {
                    i += 1;
                }
                i += 1; // the duration
            }
            "flock" => {
                // flock [options] FILE|FD COMMAND… (`-c` is read as code).
                while let Some(a) = rest.get(i).and_then(Arg::lit) {
                    if !a.starts_with('-') {
                        break;
                    }
                    if matches!(a, "-c" | "--command") {
                        return &rest[rest.len()..];
                    }
                    i += if matches!(a, "-w" | "--timeout" | "-E" | "--conflict-exit-code") { 2 } else { 1 };
                }
                i += 1; // the lock file
            }
            _ => return rest,
        }
        if i >= rest.len() {
            return &rest[rest.len()..];
        }
        rest = &rest[i..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lits(c: &SimpleCmd) -> Vec<String> {
        c.argv.iter().map(|a| a.raw().to_string()).collect()
    }

    #[test]
    fn finds_commands_in_every_construct() {
        let a = analyze("cd x && { git push origin main; } || (echo hi | git push) ; for f in a; do git push; done; f() { git push; }; echo $(git push)").unwrap();
        let pushes = a.commands.iter().filter(|c| c.argv.get(1).and_then(Arg::lit) == Some("push")).count();
        assert_eq!(pushes, 5, "{:?}", a.commands);
        let piped = a.commands.iter().find(|c| lits(c) == ["git", "push"] && c.stdin == Stdin::Pipe);
        assert!(piped.is_some());
    }

    #[test]
    fn quotes_and_escapes_resolve_and_expansions_do_not() {
        assert_eq!(resolve_word("'a b'"), Arg::Lit("a b".into()));
        assert_eq!(resolve_word("\"a b\""), Arg::Lit("a b".into()));
        assert_eq!(resolve_word("a\\ b"), Arg::Lit("a b".into()));
        assert!(matches!(resolve_word("$X"), Arg::Unresolved(_)));
        assert!(matches!(resolve_word("\"$X\""), Arg::Unresolved(_)));
        assert!(matches!(resolve_word("$(cat f)"), Arg::Unresolved(_)));
        assert!(matches!(resolve_word("*.txt"), Arg::Unresolved(_)));
        assert_eq!(resolve_word("'*.txt'"), Arg::Lit("*.txt".into()));
    }

    #[test]
    fn stdin_sources() {
        let a = analyze("sendmail -t < mail.txt").unwrap();
        assert_eq!(a.commands[0].stdin, Stdin::File("mail.txt".into()));
        let a = analyze("sendmail -t <<'EOF'\nTo: a\n\nhi $X\nEOF\n").unwrap();
        assert_eq!(a.commands[0].stdin, Stdin::Text("To: a\n\nhi $X\n".into()));
        let a = analyze("sendmail -t <<EOF\nhi $X\nEOF\n").unwrap();
        assert!(matches!(a.commands[0].stdin, Stdin::Unresolved(_)));
        let a = analyze("sendmail -t <<< 'hello'").unwrap();
        assert_eq!(a.commands[0].stdin, Stdin::Text("hello\n".into()));
    }

    #[test]
    fn eval_and_sh_c_are_read_when_literal() {
        let a = analyze("bash -c 'git push origin main'").unwrap();
        assert!(a.commands.iter().any(|c| c.nested && lits(c) == ["git", "push", "origin", "main"]));
        let a = analyze("eval git push").unwrap();
        assert!(a.commands.iter().any(|c| c.nested && lits(c) == ["git", "push"]));
        let a = analyze("sh -c \"$CMD\"").unwrap();
        assert_eq!(a.opaque.len(), 1);
        let a = analyze("eval \"$CMD\"").unwrap();
        assert_eq!(a.opaque.len(), 1);
    }

    #[test]
    fn wrappers_are_unwrapped() {
        let a = analyze("env A=1 timeout 30 nice -n 5 git push").unwrap();
        let c = unwrap_command(&a.commands[0].argv);
        assert_eq!(c.iter().map(|a| a.raw()).collect::<Vec<_>>(), ["git", "push"]);
    }
}
