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

use super::expand::{self, Scope, Tok, Val, Word};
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
    /// What each word of `argv` expands to ([`expand::expand_word`]), with
    /// the variables the text set before this command.
    pub words: Vec<Vec<Word>>,
    /// Files redirections read (`<`, `<>`, any descriptor), expanded.
    pub reads: Vec<Vec<Word>>,
    /// Files redirections write (`>`, `>>`, `>|`, `<>`, `&>`, `>&file`),
    /// expanded.
    pub write_words: Vec<Vec<Word>>,
    /// The folders the command may run in.
    pub cwds: Vec<Option<PathBuf>>,
    /// For a command `find -exec` runs: the folders find searches; the words
    /// holding `{}` name paths inside them.
    pub find_roots: Option<Vec<Word>>,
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
    /// Variables and folders the text has set so far (while walking).
    pub(crate) scope: Scope,
}

const MAX_DEPTH: usize = 6;

/// Parse `command` and list its simple commands. Script files are read
/// relative to the current folder.
pub fn analyze(command: &str) -> Result<Analysis, String> {
    analyze_in(command, Path::new("."))
}

/// [`analyze`] with the folder script files are read from.
pub fn analyze_in(command: &str, cwd: &Path) -> Result<Analysis, String> {
    let mut a = Analysis { scope: Scope::new(cwd), ..Analysis::default() };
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
        for ast::CompoundListItem(ao, sep) in &l.0 {
            // A background job runs in a subshell.
            let bg = matches!(sep, ast::SeparatorOperator::Async);
            self.a.scope.cond += usize::from(bg);
            self.pipeline(&ao.first);
            for more in &ao.additional {
                // The right side of `&&` / `||` may not run.
                self.a.scope.cond += 1;
                match more {
                    ast::AndOr::And(p) | ast::AndOr::Or(p) => self.pipeline(p),
                }
                self.a.scope.cond -= 1;
            }
            self.a.scope.cond -= usize::from(bg);
        }
    }

    fn pipeline(&mut self, p: &ast::Pipeline) {
        // The stages of a pipeline run in subshells.
        let sub = usize::from(p.seq.len() > 1);
        self.a.scope.cond += sub;
        for (i, c) in p.seq.iter().enumerate() {
            let stdin = if i == 0 { Stdin::Inherit } else { Stdin::Pipe };
            self.command(c, stdin);
        }
        self.a.scope.cond -= sub;
    }

    fn command(&mut self, c: &ast::Command, stdin: Stdin) {
        match c {
            ast::Command::Simple(s) => self.simple(s, stdin),
            ast::Command::Compound(cc, redirects) => {
                let inner = match redirects.as_ref().and_then(|r| self.stdin_of(&r.0)) {
                    Some(s) => s,
                    None => stdin,
                };
                // The files the compound command's redirections open.
                if let Some(r) = redirects {
                    self.push_redirect_only(&r.0);
                }
                self.compound(cc, inner);
            }
            ast::Command::Function(f) => {
                self.a.scope.cond += 1;
                self.compound(&f.body.0, Stdin::Inherit);
                self.a.scope.cond -= 1;
            }
            ast::Command::ExtendedTest(_, _) => {}
        }
    }

    /// A loop body: walked once for the values its own assignments give
    /// the next iteration (the commands found are dropped), then again.
    fn loop_lists(&mut self, lists: &[&ast::CompoundList]) {
        self.a.scope.cond += 1;
        if self.depth < 3 {
            let (c, o, i) = (self.a.commands.len(), self.a.opaque.len(), self.a.interpreted.len());
            for l in lists {
                self.list(l);
            }
            self.a.commands.truncate(c);
            self.a.opaque.truncate(o);
            self.a.interpreted.truncate(i);
        }
        for l in lists {
            self.list(l);
        }
        self.a.scope.cond -= 1;
    }

    fn compound(&mut self, c: &ast::CompoundCommand, _stdin: Stdin) {
        match c {
            ast::CompoundCommand::BraceGroup(b) => self.list(&b.list),
            ast::CompoundCommand::Subshell(s) => {
                self.a.scope.cond += 1;
                self.list(&s.list);
                self.a.scope.cond -= 1;
            }
            ast::CompoundCommand::ForClause(f) => {
                let mut vals: Vec<Val> = Vec::new();
                match &f.values {
                    Some(words) => {
                        for w in words {
                            self.substitutions_in(&w.value);
                            for alt in expand::expand_word(&w.value, &self.a.scope) {
                                vals.extend(expand::loop_values(&alt, &self.a.scope.cwds));
                            }
                        }
                    }
                    None => vals.push(Val::Any),
                }
                let name = f.variable_name.clone();
                let before = self.a.scope.lookup(&name);
                let saved = self.a.scope.saved(&name);
                self.a.scope.set_exact(&name, vals.clone());
                self.loop_lists(&[&f.body.list]);
                let mut after = before;
                for v in vals.into_iter().chain(self.a.scope.lookup(&name)) {
                    if !after.contains(&v) {
                        after.push(v);
                    }
                }
                self.a.scope.restore(&name, saved);
                self.a.scope.set_exact(&name, after);
            }
            ast::CompoundCommand::ArithmeticForClause(f) => self.loop_lists(&[&f.body.list]),
            ast::CompoundCommand::CaseClause(cc) => {
                self.substitutions_in(&cc.value.value);
                self.a.scope.cond += 1;
                for item in &cc.cases {
                    if let Some(l) = &item.cmd {
                        self.list(l);
                    }
                }
                self.a.scope.cond -= 1;
            }
            ast::CompoundCommand::IfClause(i) => {
                self.list(&i.condition);
                self.a.scope.cond += 1;
                self.list(&i.then);
                for e in i.elses.iter().flatten() {
                    if let Some(c) = &e.condition {
                        self.list(c);
                    }
                    self.list(&e.body);
                }
                self.a.scope.cond -= 1;
            }
            ast::CompoundCommand::WhileClause(w) | ast::CompoundCommand::UntilClause(w) => {
                self.loop_lists(&[&w.0, &w.1.list]);
            }
            ast::CompoundCommand::Coprocess(c) => {
                self.a.scope.cond += 1;
                self.command(&c.body, Stdin::Inherit);
                self.a.scope.cond -= 1;
            }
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

    /// Code run by another shell or inside a substitution: its assignments
    /// count as possible values only.
    fn nested_text(&mut self, text: &str, what: &str) {
        self.a.scope.cond += 1;
        if let Err(e) = walk_text(text, self.depth + 1, true, &self.cwd.clone(), self.a) {
            self.a.opaque.push(format!("{what} that does not parse: {e}"));
        }
        self.a.scope.cond -= 1;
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
                ast::IoRedirect::OutputAndError(w, _) => self.substitutions_in(&w.value),
                _ => {}
            }
        }
        out
    }

    /// The files a redirection list reads and writes, expanded.
    fn redirect_files(&self, items: &[ast::IoRedirect]) -> (Vec<Vec<Word>>, Vec<Vec<Word>>) {
        use ast::{IoFileRedirectKind as K, IoFileRedirectTarget as T};
        let (mut reads, mut writes) = (Vec::new(), Vec::new());
        let ex = |w: &ast::Word| expand::expand_word(&w.value, &self.a.scope);
        for r in items {
            match r {
                ast::IoRedirect::File(_, K::Read, T::Filename(w)) => reads.push(ex(w)),
                ast::IoRedirect::File(_, K::ReadAndWrite, T::Filename(w)) => {
                    reads.push(ex(w));
                    writes.push(ex(w));
                }
                ast::IoRedirect::File(_, K::Write | K::Append | K::Clobber, T::Filename(w)) => writes.push(ex(w)),
                ast::IoRedirect::File(_, K::DuplicateOutput | K::DuplicateInput, T::Filename(w) | T::Duplicate(w)) => {
                    // `>&file` writes a file; `>&2` and `>&-` are descriptors.
                    let alts = ex(w);
                    let fd = alts.iter().all(|a| {
                        expand::literal(a).is_some_and(|t| t == "-" || (!t.is_empty() && t.trim_end_matches('-').chars().all(|c| c.is_ascii_digit())))
                    });
                    if !fd {
                        writes.push(alts);
                    }
                }
                ast::IoRedirect::OutputAndError(w, _) => writes.push(ex(w)),
                _ => {}
            }
        }
        (reads, writes)
    }

    /// A command with redirections and nothing else (`> f`, `< f`, the
    /// redirections of a compound command): recorded so the files count.
    fn push_redirect_only(&mut self, items: &[ast::IoRedirect]) {
        let (reads, write_words) = self.redirect_files(items);
        if reads.is_empty() && write_words.is_empty() {
            return;
        }
        self.a.commands.push(SimpleCmd {
            argv: Vec::new(),
            stdin: Stdin::Inherit,
            nested: true,
            assigns: Vec::new(),
            writes: Vec::new(),
            other_redirects: Vec::new(),
            words: Vec::new(),
            reads,
            write_words,
            cwds: self.a.scope.cwds.clone(),
            find_roots: None,
        });
    }

    fn simple(&mut self, s: &ast::SimpleCommand, stdin: Stdin) {
        let mut argv = Vec::new();
        let mut words: Vec<Vec<Word>> = Vec::new();
        let mut redirects = Vec::new();
        let mut assigns = Vec::new();
        let mut assign_raw: Vec<(String, String)> = Vec::new();
        let fd_path = || vec!["/dev/fd/63".chars().map(|c| Tok::Ch(c, false)).collect::<Word>()];
        for item in s.prefix.iter().flat_map(|p| p.0.iter()) {
            match item {
                ast::CommandPrefixOrSuffixItem::IoRedirect(r) => redirects.push(r.clone()),
                ast::CommandPrefixOrSuffixItem::AssignmentWord(a, w) => {
                    self.substitutions_in(&w.value);
                    let name = a.to_string();
                    let (n, v) = name.split_once('=').unwrap_or((name.as_str(), ""));
                    assigns.push((n.to_string(), resolve_word(v)));
                    assign_raw.push((n.to_string(), v.to_string()));
                }
                ast::CommandPrefixOrSuffixItem::Word(w) => {
                    self.substitutions_in(&w.value);
                    argv.push(resolve_word(&w.value));
                    words.push(expand::expand_word(&w.value, &self.a.scope));
                }
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, sub) => {
                    self.list(&sub.list);
                    argv.push(Arg::Unresolved("<(…)".into()));
                    words.push(fd_path());
                }
            }
        }
        if let Some(w) = &s.word_or_name {
            self.substitutions_in(&w.value);
            argv.push(resolve_word(&w.value));
            words.push(expand::expand_word(&w.value, &self.a.scope));
        }
        for item in s.suffix.iter().flat_map(|p| p.0.iter()) {
            match item {
                ast::CommandPrefixOrSuffixItem::IoRedirect(r) => redirects.push(r.clone()),
                ast::CommandPrefixOrSuffixItem::Word(w) | ast::CommandPrefixOrSuffixItem::AssignmentWord(_, w) => {
                    self.substitutions_in(&w.value);
                    argv.push(resolve_word(&w.value));
                    words.push(expand::expand_word(&w.value, &self.a.scope));
                }
                ast::CommandPrefixOrSuffixItem::ProcessSubstitution(_, sub) => {
                    self.list(&sub.list);
                    argv.push(Arg::Unresolved("<(…)".into()));
                    words.push(fd_path());
                }
            }
        }
        let stdin = self.stdin_of(&redirects).unwrap_or(stdin);
        let (reads, write_words) = self.redirect_files(&redirects);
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
                ast::IoRedirect::OutputAndError(w, _) => {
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
        let cwds = self.a.scope.cwds.clone();
        if !argv.is_empty() || !reads.is_empty() || !write_words.is_empty() || !assigns.is_empty() {
            self.a.commands.push(SimpleCmd {
                argv: argv.clone(),
                stdin,
                nested: self.nested,
                assigns,
                writes,
                other_redirects,
                words: words.clone(),
                reads,
                write_words,
                cwds: cwds.clone(),
                find_roots: None,
            });
        }
        for d in derived {
            let mut dargv: Vec<Arg> = d.args.iter().map(|&i| argv[i].clone()).collect();
            let mut dwords: Vec<Vec<Word>> = d
                .args
                .iter()
                .map(|&i| if d.roots.is_some() && argv[i].raw().contains("{}") { vec![vec![Tok::Any]] } else { words[i].clone() })
                .collect();
            for a in &mut dargv {
                if d.roots.is_some() && a.raw().contains("{}") {
                    *a = Arg::Unresolved(a.raw().to_string());
                }
            }
            if let Some(input) = &d.input {
                dargv.push(Arg::Unresolved(input.clone()));
                dwords.push(vec![vec![Tok::Any]]);
            }
            let find_roots = d.roots.as_ref().map(|r| match r {
                Some(idx) if idx.is_empty() => vec![vec![Tok::Ch('.', false)]],
                Some(idx) => idx.iter().flat_map(|&i| words[i].clone()).collect(),
                None => vec![vec![Tok::Any]],
            });
            self.a.commands.push(SimpleCmd {
                argv: dargv,
                stdin: Stdin::Pipe,
                nested: true,
                assigns: Vec::new(),
                writes: Vec::new(),
                other_redirects: Vec::new(),
                words: dwords,
                reads: Vec::new(),
                write_words: Vec::new(),
                cwds: cwds.clone(),
                find_roots,
            });
        }
        self.scope_effects(&argv, &words, &assign_raw);
    }

    /// What a command changes for the words after it: variables and the
    /// working folder.
    fn scope_effects(&mut self, argv: &[Arg], words: &[Vec<Word>], assign_raw: &[(String, String)]) {
        let is_name = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !s.starts_with(|c: char| c.is_ascii_digit());
        if argv.is_empty() {
            // `NAME=value`: set in the shell.
            for (n, v) in assign_raw {
                let vals = if v.starts_with('(') { vec![Val::Any] } else { expand::assigned(&expand::expand_word(v, &self.a.scope)) };
                if n.ends_with('+') {
                    self.a.scope.assign(n.trim_end_matches('+'), vec![Val::Any]);
                } else {
                    self.a.scope.assign(n, vals);
                }
            }
            return;
        }
        let off = argv.len() - unwrap_command(argv).len();
        let Some(prog) = argv.get(off).and_then(Arg::lit).map(program_name) else { return };
        let args = &words[(off + 1).min(words.len())..];
        let lits: Vec<Option<String>> = args.iter().map(|alts| match alts.as_slice() { [w] => expand::literal(w), _ => None }).collect();
        match prog.as_str() {
            "export" | "local" | "declare" | "typeset" | "readonly" => {
                let reference = lits.iter().flatten().any(|l| l.starts_with('-') && l.contains(['n', 'a', 'A']));
                for (alts, lit) in args.iter().zip(&lits) {
                    if lit.as_deref().is_some_and(|l| l.starts_with('-')) {
                        continue;
                    }
                    let mut by_name: Vec<(String, Vec<Word>)> = Vec::new();
                    for w in alts {
                        let Some(eq) = w.iter().position(|t| *t == Tok::Ch('=', false) || *t == Tok::Ch('=', true)) else { continue };
                        let Some(n) = expand::literal(&w[..eq].to_vec()) else { continue };
                        let n = n.trim_end_matches('+').to_string();
                        match by_name.iter_mut().find(|(x, _)| *x == n) {
                            Some((_, v)) => v.push(w[eq + 1..].to_vec()),
                            None => by_name.push((n, vec![w[eq + 1..].to_vec()])),
                        }
                    }
                    for (n, vals) in by_name {
                        if is_name(&n) {
                            let v = if reference { vec![Val::Any] } else { expand::assigned(&vals) };
                            self.a.scope.assign(&n, v);
                        }
                    }
                }
            }
            "read" | "mapfile" | "readarray" | "getopts" | "printf" | "select" => {
                for l in lits.iter().flatten() {
                    if is_name(l) && (prog != "printf" || lits.iter().flatten().any(|x| x == "-v")) {
                        self.a.scope.assign(l, vec![Val::Any]);
                    }
                }
            }
            "unset" => {
                for l in lits.iter().flatten() {
                    if is_name(l) {
                        self.a.scope.assign(l, vec![Val::Text(String::new())]);
                    }
                }
            }
            "cd" | "pushd" => {
                let ops: Vec<&Vec<Word>> =
                    args.iter().zip(&lits).filter(|(_, l)| !l.as_deref().is_some_and(|l| l.starts_with('-') && l.len() > 1)).map(|(a, _)| a).collect();
                let dirs = match ops.as_slice() {
                    [] => vec![std::env::var("HOME").ok().map(PathBuf::from)],
                    [one] => expand::cd_targets(one, &self.a.scope),
                    _ => vec![None],
                };
                self.a.scope.add_cwds(dirs);
            }
            _ => {}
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
        let joined_rest = |from: usize| -> Option<String> {
            argv.get(from..).and_then(|r| r.iter().map(|a| a.lit().map(shell_quote)).collect::<Option<Vec<_>>>().map(|v| v.join(" ")))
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
            } else if let Some(f) = shell_script_operand(argv) {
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

/// The script operand of a shell command (`bash [options] FILE`): `None`
/// when there is none or `-s` makes the shell read its standard input.
/// Option values (`-o pipefail`, `-O extglob`, `--rcfile FILE`) are skipped.
fn shell_script_operand(argv: &[Arg]) -> Option<&Arg> {
    let mut i = 1;
    while let Some(a) = argv.get(i) {
        let w = a.raw();
        if w == "--" {
            return argv.get(i + 1);
        }
        if (w.starts_with('-') || w.starts_with('+')) && w.len() > 1 {
            if matches!(w, "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file") {
                i += 1;
            } else if !w.starts_with("--") && w[1..].contains('s') {
                return None;
            }
            i += 1;
            continue;
        }
        return Some(a);
    }
    None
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

/// A command another command runs for each input item.
struct Derived {
    /// Indices into the parent's argv.
    args: Vec<usize>,
    /// `find -exec`: the indices of the folders find searches (`None`
    /// inside: they cannot be known, as with `fd`); words holding
    /// `{}` name paths inside them.
    roots: Option<Option<Vec<usize>>>,
    /// `xargs`: a last argument the input supplies.
    input: Option<String>,
}

/// Commands a command runs for each input item: `find -exec CMD ;` and
/// `xargs CMD` (whose input adds arguments the hook cannot read).
fn derived_commands(argv_all: &[Arg]) -> Vec<Derived> {
    let argv = unwrap_command(argv_all);
    let off = argv_all.len() - argv.len();
    let Some(prog) = argv.first().and_then(Arg::lit).map(program_name) else { return Vec::new() };
    let mut out = Vec::new();
    match prog.as_str() {
        "find" | "fd" | "fdfind" => {
            let roots = if prog == "find" {
                let mut i = 1;
                while let Some(a) = argv.get(i).and_then(Arg::lit) {
                    match a {
                        "-L" | "-H" | "-P" | "-E" | "-X" | "-s" | "-x" | "-d" => {}
                        "-f" => i += 1,
                        _ => break,
                    }
                    i += 1;
                }
                let start = i;
                while argv.get(i).is_some_and(|a| !a.raw().starts_with('-') && !matches!(a.raw(), "(" | "!" | "\\(" | "\\!")) {
                    i += 1;
                }
                // With `-L`/`-follow`, links inside the folders lead
                // elsewhere; as with a script file, the hook checks only the
                // folders named.
                if start == i {
                    Some(Vec::new()) // filled with "." below
                } else {
                    Some((start..i).map(|j| j + off).collect())
                }
            } else {
                None
            };
            let mut i = 1;
            while i < argv.len() {
                let a = argv[i].raw();
                if matches!(a, "-exec" | "-execdir" | "-ok" | "-okdir" | "-x" | "--exec" | "-X" | "--exec-batch") {
                    let mut cmd = Vec::new();
                    i += 1;
                    while i < argv.len() && !matches!(argv[i].raw(), ";" | "+" | "\\;") {
                        cmd.push(i + off);
                        i += 1;
                    }
                    if !cmd.is_empty() {
                        out.push(Derived { args: cmd, roots: Some(roots.clone()), input: None });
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
                let cmd: Vec<usize> = (i..argv.len()).take_while(|&j| argv[j].raw() != ":::").map(|j| j + off).collect();
                out.push(Derived { args: cmd, roots: None, input: Some(format!("<{prog} input>")) });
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

pub(crate) fn heredoc_text(doc: &ast::IoHereDocument) -> Stdin {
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

/// The output of a command substitution when it is fixed before the
/// command runs: `cat` of a here-document, `echo` and `printf` of literal
/// text, `pwd`, `basename`, `dirname`, `mktemp` (its random part as
/// [`Tok::Wild`]) and `date` with a format without `/`.
pub(crate) fn static_output(text: &str, scope: &Scope, depth: usize) -> Option<expand::SubOut> {
    use expand::SubOut;
    if depth > 4 {
        return None;
    }
    let mut p = brush_parser::Parser::new(std::io::BufReader::new(text.as_bytes()), &options());
    let program = p.parse_program().ok()?;
    let [cc] = program.complete_commands.as_slice() else { return None };
    let [item] = cc.0.as_slice() else { return None };
    if !item.0.additional.is_empty() || item.0.first.seq.len() != 1 {
        return None;
    }
    let ast::Command::Simple(s) = &item.0.first.seq[0] else { return None };
    let mut words: Vec<String> = Vec::new();
    let mut heredoc: Option<Stdin> = None;
    let mut other = false;
    for it in s.prefix.iter().flat_map(|p| p.0.iter()).chain(s.suffix.iter().flat_map(|p| p.0.iter())) {
        match it {
            ast::CommandPrefixOrSuffixItem::Word(w) => words.push(w.value.clone()),
            ast::CommandPrefixOrSuffixItem::IoRedirect(ast::IoRedirect::HereDocument(fd, doc)) if fd.unwrap_or(0) == 0 => {
                heredoc = Some(heredoc_text(doc))
            }
            _ => other = true,
        }
    }
    if other {
        return None;
    }
    let name = s.word_or_name.as_ref()?.value.clone();
    let prog = match resolve_word(&name) {
        Arg::Lit(n) => program_name(&n),
        Arg::Unresolved(_) => return None,
    };
    let mut args: Vec<String> = Vec::new();
    let mut arg_words: Vec<expand::Word> = Vec::new();
    for w in &words {
        match expand::expand_word_at(w, scope, depth).as_slice() {
            [one] => {
                args.push(expand::literal(one)?);
                arg_words.push(one.clone());
            }
            _ => return None,
        }
    }
    let globbed = arg_words.iter().any(expand::has_glob);
    if globbed && prog != "echo" {
        return None;
    }
    let lit = |s: &str| -> expand::Word { s.chars().map(|c| Tok::Ch(c, false)).collect() };
    match prog.as_str() {
        "cat" if args.is_empty() => match heredoc? {
            Stdin::Text(t) => Some(SubOut::Text(t)),
            _ => None,
        },
        "echo" if heredoc.is_none() => {
            let mut a: &[String] = &args;
            let mut nl = "\n";
            if a.first().is_some_and(|x| x == "-n") {
                a = &a[1..];
                nl = "";
            }
            if a.iter().any(|x| x.contains('\\') || x.starts_with('-')) {
                return None;
            }
            if globbed {
                // A glob prints the files it matches (or itself): the output
                // is each argument as a glob, one word each.
                let skip = arg_words.len() - a.len();
                let mut w = expand::Word::new();
                for (i, x) in arg_words[skip..].iter().enumerate() {
                    if i > 0 {
                        w.push(Tok::Split);
                    }
                    w.extend(x.iter().cloned());
                }
                return Some(SubOut::Word(w));
            }
            Some(SubOut::Text(format!("{}{}", a.join(" "), nl)))
        }
        "printf" if heredoc.is_none() && args.len() == 1 && !args[0].contains(['%', '\\']) => Some(SubOut::Text(args[0].clone())),
        "pwd" if heredoc.is_none() && args.iter().all(|a| a == "-L" || a == "-P") => match scope.cwds.as_slice() {
            [Some(c)] => Some(SubOut::Text(c.to_string_lossy().into_owned())),
            _ => None,
        },
        "basename" | "dirname" if heredoc.is_none() && args.len() == 1 => {
            let p = Path::new(&args[0]);
            let v = if prog == "basename" {
                p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
            } else {
                p.parent().map(|n| n.to_string_lossy().into_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| ".".into())
            };
            Some(SubOut::Text(v))
        }
        "mktemp" if heredoc.is_none() => {
            let tmp = std::env::var("TMPDIR").ok().filter(|t| !t.is_empty()).unwrap_or_else(|| "/tmp".into());
            let tmp = tmp.trim_end_matches('/').to_string();
            let mut template: Option<String> = None;
            let mut prefix: Option<String> = None;
            let mut dir: Option<String> = None;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "-d" | "-q" | "-u" | "--directory" | "--quiet" | "--dry-run" => {}
                    "-t" => {
                        i += 1;
                        prefix = Some(args.get(i)?.clone());
                    }
                    "-p" | "--tmpdir" => {
                        i += 1;
                        dir = Some(args.get(i)?.clone());
                    }
                    a if a.starts_with('-') => return None,
                    a => template = Some(a.to_string()),
                }
                i += 1;
            }
            let mut w: expand::Word = Vec::new();
            match (template, prefix) {
                (Some(t), _) => {
                    let base = t.trim_end_matches('X');
                    if let Some(d) = dir {
                        w.extend(lit(&format!("{}/", d.trim_end_matches('/'))));
                    } else if !t.starts_with('/') {
                        // BSD mktemp writes a relative template in the
                        // current folder; GNU's --tmpdir is not given.
                        match scope.cwds.as_slice() {
                            [Some(c)] => w.extend(lit(&format!("{}/", c.to_string_lossy()))),
                            _ => return None,
                        }
                    }
                    w.extend(lit(base));
                }
                (None, Some(pre)) => w.extend(lit(&format!("{}/{pre}.", dir.unwrap_or(tmp)))),
                (None, None) => w.extend(lit(&format!("{}/tmp.", dir.unwrap_or(tmp)))),
            }
            w.push(Tok::Wild);
            Some(SubOut::Word(w))
        }
        "date" if heredoc.is_none() => {
            let ok = match args.as_slice() {
                [] => true,
                [f] => f.starts_with('+') && !f.contains('/') && !["%D", "%x", "%c", "%r", "%v"].iter().any(|x| f.contains(x)),
                _ => false,
            };
            ok.then(|| SubOut::Word(vec![Tok::Wild]))
        }
        _ => None,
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
    fn zsh_alternation_does_not_parse_as_bash() {
        assert!(analyze("wc -l src/(main|lib).rs").is_err());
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
