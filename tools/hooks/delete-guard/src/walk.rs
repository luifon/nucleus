//! Walks the parsed command and records every delete action (`Op`) and every
//! part the guard cannot read (`refusals`).
//!
//! The walker visits every part of the command that can run: each command of
//! a `&&`/`||`/`;` list, each pipeline stage, subshells, brace groups, the
//! bodies of `if`/`while`/`for`/`case` and functions, command substitutions,
//! process substitutions, and the code of `sh -c`, `bash -c`, `eval` and
//! shell heredocs when it is literal text. It follows `cd` so relative paths
//! resolve against the folder the action runs in.

use crate::inline::{self, Lang};
use crate::model::{DockerKind, Op, XargsSpec};
use crate::sql;
use crate::words::{self, Unresolved};
use brush_parser::ast;
use std::path::{Path, PathBuf};

pub struct Env {
    pub home: PathBuf,
    /// The session's working folder (the hook input's `cwd`).
    pub cwd: PathBuf,
}

#[derive(Debug, Default)]
pub struct Found {
    pub ops: Vec<Op>,
    /// One line per part that cannot be read: `<command>: <reason>`.
    pub refusals: Vec<String>,
}

const MAX_DEPTH: usize = 8;

/// Parse `command` with the bash grammar.
pub fn parse(command: &str) -> Result<ast::Program, String> {
    let mut p = brush_parser::Parser::new(
        std::io::BufReader::new(command.as_bytes()),
        &words::options(),
    );
    p.parse_program().map_err(|e| e.to_string())
}

/// Find every delete action in `command`. `Err` is a parse failure.
pub fn analyze(command: &str, env: &Env) -> Result<Found, String> {
    let program = parse(command)?;
    let mut w = Walker {
        env,
        found: Found::default(),
        depth: 0,
    };
    let mut scope = Scope {
        cwd: Some(env.cwd.clone()),
    };
    w.program(&program, &mut scope);
    Ok(w.found)
}

#[derive(Clone, Debug)]
struct Scope {
    /// The folder commands run in; `None` after a `cd` the guard cannot
    /// resolve.
    cwd: Option<PathBuf>,
}

/// Where a command's standard input comes from.
#[derive(Clone)]
enum Stdin<'p> {
    /// The terminal or the caller's input: nothing the guard can read.
    Inherit,
    /// Earlier stages of the same pipeline.
    Pipe(&'p [ast::Command]),
    /// A heredoc or here-string: its text, or why it cannot be read.
    Text(Result<String, String>),
    /// `< file`.
    File(PathBuf),
}

/// One argument: the raw word and its literal value.
#[derive(Clone, Debug)]
struct Arg {
    raw: String,
}

struct Walker<'e> {
    env: &'e Env,
    found: Found,
    depth: usize,
}

fn basename(name: &str) -> &str {
    let b = name.rsplit('/').next().unwrap_or(name);
    // Homebrew's GNU tools: grm, gfind, …
    match b {
        "grm" | "grmdir" | "gunlink" | "gfind" | "gxargs" | "gtruncate" => &b[1..],
        _ => b,
    }
}

fn is_shell(name: &str) -> bool {
    matches!(name, "sh" | "bash" | "zsh" | "dash" | "ksh")
}

fn is_delete_program(name: &str) -> bool {
    matches!(name, "rm" | "rmdir" | "unlink")
}

impl<'e> Walker<'e> {
    fn refuse(&mut self, what: &str, why: impl AsRef<str>) {
        let what = what.trim();
        let what = if what.chars().count() > 120 {
            format!("{}…", what.chars().take(120).collect::<String>())
        } else {
            what.to_string()
        };
        self.found
            .refusals
            .push(format!("`{what}`: {}", why.as_ref()));
    }

    fn home(&self) -> &Path {
        &self.env.home
    }

    /// Parse and walk shell code found inside the command (a substitution,
    /// `sh -c`, `eval`), in a copy of the scope.
    fn nested(&mut self, code: &str, scope: &Scope, what: &str) {
        if self.depth >= MAX_DEPTH {
            self.refuse(what, "the command nests shell code too deeply");
            return;
        }
        match parse(code) {
            Ok(program) => {
                self.depth += 1;
                let mut s = scope.clone();
                self.program(&program, &mut s);
                self.depth -= 1;
            }
            Err(e) => self.refuse(
                what,
                format!("the shell code inside it cannot be parsed ({e})"),
            ),
        }
    }

    fn program(&mut self, p: &ast::Program, scope: &mut Scope) {
        for cc in &p.complete_commands {
            self.list(cc, scope);
        }
    }

    fn list(&mut self, l: &ast::CompoundList, scope: &mut Scope) {
        for item in &l.0 {
            self.and_or(&item.0, scope);
        }
    }

    fn and_or(&mut self, a: &ast::AndOrList, scope: &mut Scope) {
        self.pipeline(&a.first, scope);
        for next in &a.additional {
            match next {
                ast::AndOr::And(p) | ast::AndOr::Or(p) => self.pipeline(p, scope),
            }
        }
    }

    fn pipeline(&mut self, p: &ast::Pipeline, scope: &mut Scope) {
        if p.seq.len() == 1 {
            self.command(&p.seq[0], scope, Stdin::Inherit);
            return;
        }
        for (i, cmd) in p.seq.iter().enumerate() {
            let mut s = scope.clone();
            let stdin = if i == 0 {
                Stdin::Inherit
            } else {
                Stdin::Pipe(&p.seq[..i])
            };
            self.command(cmd, &mut s, stdin);
        }
    }

    fn command(&mut self, c: &ast::Command, scope: &mut Scope, stdin: Stdin) {
        match c {
            ast::Command::Simple(sc) => self.simple(sc, scope, stdin),
            ast::Command::Compound(cc, redirects) => {
                if let Some(r) = redirects {
                    for io in &r.0 {
                        self.redirect(io, scope, &c.to_string());
                    }
                }
                self.compound(cc, scope);
            }
            ast::Command::Function(f) => {
                let mut s = scope.clone();
                if let Some(r) = &f.body.1 {
                    for io in &r.0 {
                        self.redirect(io, &s, &c.to_string());
                    }
                }
                self.compound(&f.body.0, &mut s);
            }
            ast::Command::ExtendedTest(t, redirects) => {
                self.test_expr(&t.expr, scope);
                if let Some(r) = redirects {
                    for io in &r.0 {
                        self.redirect(io, scope, &c.to_string());
                    }
                }
            }
        }
    }

    fn test_expr(&mut self, e: &ast::ExtendedTestExpr, scope: &Scope) {
        match e {
            ast::ExtendedTestExpr::And(a, b) | ast::ExtendedTestExpr::Or(a, b) => {
                self.test_expr(a, scope);
                self.test_expr(b, scope);
            }
            ast::ExtendedTestExpr::Not(a) | ast::ExtendedTestExpr::Parenthesized(a) => {
                self.test_expr(a, scope)
            }
            ast::ExtendedTestExpr::UnaryTest(_, w) => self.word_substitutions(&w.value, scope),
            ast::ExtendedTestExpr::BinaryTest(_, a, b) => {
                self.word_substitutions(&a.value, scope);
                self.word_substitutions(&b.value, scope);
            }
        }
    }

    fn arithmetic(&mut self, text: &str) {
        if text.contains("$(") || text.contains('`') {
            self.refuse(
                text,
                "a command substitution inside an arithmetic expression",
            );
        }
    }

    fn compound(&mut self, c: &ast::CompoundCommand, scope: &mut Scope) {
        use ast::CompoundCommand as C;
        match c {
            C::Arithmetic(a) => self.arithmetic(&a.expr.value),
            C::ArithmeticForClause(f) => {
                for e in [&f.initializer, &f.condition, &f.updater]
                    .into_iter()
                    .flatten()
                {
                    self.arithmetic(&e.value);
                }
                self.list(&f.body.list, scope);
            }
            C::BraceGroup(b) => self.list(&b.list, scope),
            C::Subshell(s) => {
                let mut inner = scope.clone();
                self.list(&s.list, &mut inner);
            }
            C::ForClause(f) => {
                for w in f.values.iter().flatten() {
                    self.word_substitutions(&w.value, scope);
                }
                self.list(&f.body.list, scope);
            }
            C::CaseClause(cc) => {
                self.word_substitutions(&cc.value.value, scope);
                for item in &cc.cases {
                    for p in &item.patterns {
                        self.word_substitutions(&p.value, scope);
                    }
                    if let Some(l) = &item.cmd {
                        self.list(l, scope);
                    }
                }
            }
            C::IfClause(i) => {
                self.list(&i.condition, scope);
                self.list(&i.then, scope);
                for e in i.elses.iter().flatten() {
                    if let Some(cond) = &e.condition {
                        self.list(cond, scope);
                    }
                    self.list(&e.body, scope);
                }
            }
            C::WhileClause(w) | C::UntilClause(w) => {
                self.list(&w.0, scope);
                self.list(&w.1.list, scope);
            }
            C::Coprocess(cp) => {
                let mut inner = scope.clone();
                self.command(&cp.body, &mut inner, Stdin::Inherit);
            }
        }
    }

    /// Walk the command substitutions inside one word (they run when the word
    /// is expanded).
    fn word_substitutions(&mut self, raw: &str, scope: &Scope) {
        match words::command_substitutions(raw) {
            Ok(subs) => {
                for s in subs {
                    if s.starts_with('\u{0}') {
                        self.refuse(raw, "a command substitution nested inside a parameter or arithmetic expansion");
                    } else {
                        self.nested(&s, scope, raw);
                    }
                }
            }
            Err(Unresolved(why)) => self.refuse(raw, why),
        }
    }

    /// A redirection: record `>`-style truncation of a file, walk process
    /// substitutions and the substitutions of an expanding heredoc.
    fn redirect(&mut self, io: &ast::IoRedirect, scope: &Scope, what: &str) {
        use ast::{IoFileRedirectKind as K, IoFileRedirectTarget as T, IoRedirect as R};
        let target: Option<&ast::Word> = match io {
            R::File(_, K::Write | K::Clobber, T::Filename(w)) => Some(w),
            R::File(_, K::DuplicateOutput, T::Duplicate(w)) => {
                // `>&file` (not a descriptor number and not `-`) writes a file.
                let v = w.value.trim_end_matches('-');
                (!v.is_empty() && !v.chars().all(|c| c.is_ascii_digit())).then_some(w)
            }
            R::OutputAndError(w, false) => Some(w),
            R::File(_, _, T::ProcessSubstitution(_, sub)) => {
                let mut inner = scope.clone();
                self.list(&sub.list, &mut inner);
                None
            }
            R::File(_, _, T::Filename(w)) | R::OutputAndError(w, true) | R::HereString(_, w) => {
                self.word_substitutions(&w.value, scope);
                None
            }
            R::HereDocument(_, doc) => {
                if doc.requires_expansion {
                    self.heredoc_substitutions(&doc.doc.value, scope);
                }
                None
            }
            _ => None,
        };
        let Some(w) = target else { return };
        self.word_substitutions(&w.value, scope);
        let parsed = match words::parse(&w.value, self.home()) {
            Ok(p) => p,
            Err(Unresolved(why)) => {
                self.refuse(
                    what,
                    format!("the redirection target {why}; write the file name literally"),
                );
                return;
            }
        };
        if parsed.has_glob() {
            self.refuse(
                what,
                "the redirection target is a glob; write the file name literally",
            );
            return;
        }
        let text = parsed.text();
        if text.starts_with("/dev/") {
            return;
        }
        let Some(cwd) = scope.cwd.clone() else {
            self.refuse(
                what,
                "an earlier `cd` goes to a folder the guard cannot resolve",
            );
            return;
        };
        let p = words::absolute(&cwd, &text);
        self.found.ops.push(Op::Truncate {
            paths: vec![p],
            how: "> redirection",
        });
    }

    fn heredoc_substitutions(&mut self, body: &str, scope: &Scope) {
        match brush_parser::word::parse_heredoc(body, &words::options()) {
            Ok(pieces) => {
                for p in pieces {
                    use brush_parser::word::WordPiece as P;
                    match p.piece {
                        P::CommandSubstitution(s) | P::BackquotedCommandSubstitution(s) => {
                            self.nested(&s, scope, body)
                        }
                        P::ParameterExpansion(e) if format!("{e:?}").contains("$(") => self.refuse(
                            body,
                            "a command substitution nested inside a heredoc expansion",
                        ),
                        _ => {}
                    }
                }
            }
            Err(e) => self.refuse(body, format!("the heredoc cannot be parsed ({e})")),
        }
    }

    /// The literal text of a heredoc (quoted delimiter, or no expansions).
    fn heredoc_text(doc: &ast::IoHereDocument) -> Result<String, String> {
        if !doc.requires_expansion {
            return Ok(doc.doc.value.clone());
        }
        let pieces = brush_parser::word::parse_heredoc(&doc.doc.value, &words::options())
            .map_err(|e| format!("the heredoc cannot be parsed ({e})"))?;
        let mut out = String::new();
        for p in pieces {
            use brush_parser::word::WordPiece as P;
            match p.piece {
                P::Text(s) => out.push_str(&s),
                P::EscapeSequence(s) => out.push_str(s.strip_prefix('\\').unwrap_or(&s)),
                _ => {
                    return Err(
                        "the heredoc expands variables or commands; quote its delimiter (<<'EOF')"
                            .into(),
                    )
                }
            }
        }
        Ok(out)
    }

    fn simple(&mut self, sc: &ast::SimpleCommand, scope: &mut Scope, pipe_stdin: Stdin) {
        let what = sc.to_string();
        let mut raw_words: Vec<String> = Vec::new();
        let mut stdin = pipe_stdin;
        let mut items: Vec<&ast::CommandPrefixOrSuffixItem> = Vec::new();
        if let Some(p) = &sc.prefix {
            items.extend(p.0.iter());
        }
        let name_word = sc.word_or_name.as_ref();
        if let Some(s) = &sc.suffix {
            items.extend(s.0.iter());
        }
        if let Some(n) = name_word {
            raw_words.push(n.value.clone());
        }
        for item in &items {
            use ast::CommandPrefixOrSuffixItem as I;
            match item {
                I::Word(w) => raw_words.push(w.value.clone()),
                I::AssignmentWord(a, w) => {
                    match &a.value {
                        ast::AssignmentValue::Scalar(v) => self.word_substitutions(&v.value, scope),
                        ast::AssignmentValue::Array(vs) => {
                            for (k, v) in vs {
                                if let Some(k) = k {
                                    self.word_substitutions(&k.value, scope);
                                }
                                self.word_substitutions(&v.value, scope);
                            }
                        }
                    }
                    let _ = w;
                }
                I::ProcessSubstitution(_, sub) => {
                    let mut inner = scope.clone();
                    self.list(&sub.list, &mut inner);
                }
                I::IoRedirect(io) => {
                    self.redirect(io, scope, &what);
                    use ast::{
                        IoFileRedirectKind as K, IoFileRedirectTarget as T, IoRedirect as R,
                    };
                    match io {
                        R::HereDocument(None | Some(0), doc) => {
                            stdin = Stdin::Text(Self::heredoc_text(doc))
                        }
                        R::HereString(None | Some(0), w) => {
                            stdin = Stdin::Text(
                                words::literal(&w.value, self.home())
                                    .map(|s| s + "\n")
                                    .map_err(|u| u.0),
                            )
                        }
                        R::File(None | Some(0), K::Read, T::Filename(w)) => {
                            match (words::literal(&w.value, self.home()), &scope.cwd) {
                                (Ok(t), Some(cwd)) => stdin = Stdin::File(words::absolute(cwd, &t)),
                                (Err(u), _) => stdin = Stdin::Text(Err(u.0)),
                                (_, None) => stdin = Stdin::Text(Err("unknown folder".into())),
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        for w in &raw_words {
            self.word_substitutions(w, scope);
        }
        if raw_words.is_empty() {
            return;
        }
        let args: Vec<Arg> = raw_words.into_iter().map(|raw| Arg { raw }).collect();
        self.argv(&args, scope, stdin, &what);
    }

    fn lit(&self, a: &Arg) -> Result<String, String> {
        words::literal(&a.raw, self.home()).map_err(|u| u.0)
    }

    /// Dispatch one command line (already split into words).
    fn argv(&mut self, args: &[Arg], scope: &mut Scope, stdin: Stdin, what: &str) {
        let name = match self.lit(&args[0]) {
            Ok(n) => n,
            Err(why) => {
                self.refuse(what, format!("the command name is not literal ({why}), so the guard cannot tell what runs"));
                return;
            }
        };
        let rest = &args[1..];
        match basename(&name) {
            "sudo" | "doas" | "env" | "command" | "builtin" | "exec" | "nohup" | "time"
            | "nice" | "timeout" | "stdbuf" => {
                self.wrapper(basename(&name), rest, scope, stdin, what)
            }
            "cd" | "pushd" => {
                let target = match rest
                    .iter()
                    .find(|a| !matches!(a.raw.as_str(), "-P" | "-L" | "-e" | "-@"))
                {
                    None => Some(self.env.home.clone()),
                    Some(a) => match (self.lit(a), &scope.cwd) {
                        (Ok(t), Some(cwd)) if t != "-" => Some(words::absolute(cwd, &t)),
                        _ => None,
                    },
                };
                scope.cwd = target;
            }
            "popd" => scope.cwd = None,
            "rm" => self.rm(rest, scope, what),
            "rmdir" => self.rmdir(rest, scope, what),
            "unlink" => self.unlink(rest, scope, what),
            "truncate" => self.truncate(rest, scope, what),
            "find" => self.find(&name, rest, scope, what),
            "xargs" => self.xargs(rest, scope, stdin, what),
            "git" => self.git(&name, rest, scope, what),
            "docker" => self.docker(&name, rest, scope, what),
            "rsync" => self.rsync(&name, rest, scope, what),
            "sqlite3" => self.sqlite(&name, rest, scope, stdin, what),
            "psql" => self.psql(&name, rest, scope, stdin, what),
            "eval" => {
                let mut parts = Vec::new();
                for a in rest {
                    match self.lit(a) {
                        Ok(t) => parts.push(t),
                        Err(why) => {
                            self.refuse(what, format!("eval of text that is not literal ({why})"));
                            return;
                        }
                    }
                }
                self.nested(&parts.join(" "), scope, what);
            }
            n if is_shell(n) => self.shell(rest, scope, stdin, what),
            n => {
                if let Some(lang) = Lang::for_program(n) {
                    self.inline(lang, rest, stdin, what);
                }
            }
        }
    }

    fn wrapper(&mut self, name: &str, rest: &[Arg], scope: &mut Scope, stdin: Stdin, what: &str) {
        let mut i = 0;
        let lits: Vec<Result<String, String>> = rest.iter().map(|a| self.lit(a)).collect();
        let get = |i: usize| {
            lits.get(i)
                .and_then(|r| r.as_ref().ok())
                .map(String::as_str)
        };
        let opt_with_arg: &[&str] = match name {
            "sudo" => &[
                "-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-U", "-T", "--user", "--group",
            ],
            "doas" => &["-u", "-C"],
            "env" => &["-u", "--unset"],
            "nice" => &["-n", "--adjustment"],
            "timeout" => &["-s", "--signal", "-k", "--kill-after"],
            "exec" => &["-a"],
            "stdbuf" => &["-i", "-o", "-e"],
            _ => &[],
        };
        loop {
            let Some(a) = lits.get(i) else { return };
            let Ok(a) = a else {
                self.refuse(what, format!("`{name}` has an argument that is not literal, so the guard cannot tell what runs"));
                return;
            };
            if a == "--" {
                i += 1;
                break;
            }
            if name == "env"
                && (a == "-S"
                    || a.starts_with("--split-string")
                    || a == "-C"
                    || a.starts_with("--chdir"))
            {
                self.refuse(
                    what,
                    "`env -S` / `env -C` are not read by the guard; write the command directly",
                );
                return;
            }
            if name == "env" && !a.starts_with('-') && a.contains('=') {
                i += 1;
                continue;
            }
            if name == "command" && (a == "-v" || a == "-V") {
                return; // only looks the name up
            }
            if a.starts_with('-') && a.len() > 1 {
                i += if opt_with_arg.contains(&a.as_str()) {
                    2
                } else {
                    1
                };
                continue;
            }
            break;
        }
        if name == "timeout" {
            // The duration.
            if get(i).is_some() {
                i += 1;
            }
        }
        if i >= rest.len() {
            return;
        }
        self.argv(&rest[i..], scope, stdin, what);
    }

    /// Literal, glob-expanded operands, or a refusal.
    fn operands(&mut self, raws: &[&Arg], scope: &Scope, what: &str) -> Option<Vec<PathBuf>> {
        let Some(cwd) = scope.cwd.clone() else {
            self.refuse(
                what,
                "an earlier `cd` goes to a folder the guard cannot resolve",
            );
            return None;
        };
        let mut out = Vec::new();
        for a in raws {
            match words::expand(&a.raw, self.home(), &cwd) {
                Ok(list) => out.extend(list.iter().map(|s| words::absolute(&cwd, s))),
                Err(Unresolved(why)) => {
                    self.refuse(
                        what,
                        format!("an operand {why}; write the paths literally (globs are fine)"),
                    );
                    return None;
                }
            }
        }
        Some(out)
    }

    /// Split options from operands for rm-style programs (options may come
    /// after operands, as GNU tools accept; `--` ends options).
    fn split_options<'a>(&self, rest: &'a [Arg]) -> Result<(Vec<String>, Vec<&'a Arg>), String> {
        let mut opts = Vec::new();
        let mut operands = Vec::new();
        let mut ended = false;
        for a in rest {
            if ended {
                operands.push(a);
                continue;
            }
            // A word that is not literal is an operand; `operands` refuses it
            // with the reason. (An option is always a literal `-…` word.)
            let Ok(t) = self.lit(a) else {
                operands.push(a);
                continue;
            };
            if t == "--" {
                ended = true;
            } else if t.starts_with('-') && t.len() > 1 {
                opts.push(t);
            } else {
                operands.push(a);
            }
        }
        Ok((opts, operands))
    }

    fn rm(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        let (opts, raws) = match self.split_options(rest) {
            Ok(x) => x,
            Err(why) => return self.refuse(what, format!("an rm option is not literal ({why})")),
        };
        let (mut recursive, mut empty_dirs) = (false, false);
        for o in &opts {
            if let Some(long) = o.strip_prefix("--") {
                match long.split('=').next().unwrap_or("") {
                    "recursive" => recursive = true,
                    "dir" => empty_dirs = true,
                    "force" | "interactive" | "verbose" | "one-file-system" | "preserve-root"
                    | "no-preserve-root" => {}
                    _ => {
                        return self
                            .refuse(what, format!("the rm option {o} is not known to the guard"))
                    }
                }
                continue;
            }
            for c in o[1..].chars() {
                match c {
                    'r' | 'R' => recursive = true,
                    'd' => empty_dirs = true,
                    'f' | 'i' | 'I' | 'v' | 'P' | 'W' | 'x' => {}
                    _ => {
                        return self.refuse(
                            what,
                            format!("the rm option -{c} is not known to the guard"),
                        )
                    }
                }
            }
        }
        if let Some(paths) = self.operands(&raws, scope, what) {
            self.found.ops.push(Op::Rm {
                paths,
                recursive,
                empty_dirs,
            });
        }
    }

    fn rmdir(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        let (opts, raws) = match self.split_options(rest) {
            Ok(x) => x,
            Err(why) => {
                return self.refuse(what, format!("an rmdir option is not literal ({why})"))
            }
        };
        let parents = opts
            .iter()
            .any(|o| o == "-p" || o == "--parents" || (!o.starts_with("--") && o.contains('p')));
        let Some(cwd) = scope.cwd.clone() else {
            return self.refuse(
                what,
                "an earlier `cd` goes to a folder the guard cannot resolve",
            );
        };
        let mut paths = Vec::new();
        for a in raws {
            match words::expand(&a.raw, self.home(), &cwd) {
                Ok(list) => paths.extend(
                    list.into_iter()
                        .map(|s| (s.clone(), words::absolute(&cwd, &s))),
                ),
                Err(Unresolved(why)) => return self.refuse(what, format!("an operand {why}")),
            }
        }
        self.found.ops.push(Op::Rmdir {
            paths,
            parents,
            cwd,
        });
    }

    fn unlink(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        let (_, raws) = match self.split_options(rest) {
            Ok(x) => x,
            Err(why) => {
                return self.refuse(what, format!("an unlink argument is not literal ({why})"))
            }
        };
        if let Some(paths) = self.operands(&raws, scope, what) {
            for path in paths {
                self.found.ops.push(Op::Unlink { path });
            }
        }
    }

    fn truncate(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        let mut raws = Vec::new();
        let mut i = 0;
        while i < rest.len() {
            let t = match self.lit(&rest[i]) {
                Ok(t) => t,
                Err(_) => {
                    raws.push(&rest[i]);
                    i += 1;
                    continue;
                }
            };
            if matches!(t.as_str(), "-s" | "-r" | "--size" | "--reference") {
                i += 2;
                continue;
            }
            if t.starts_with('-') && t.len() > 1 {
                i += 1;
                continue;
            }
            raws.push(&rest[i]);
            i += 1;
        }
        if let Some(paths) = self.operands(&raws, scope, what) {
            self.found.ops.push(Op::Truncate {
                paths,
                how: "truncate",
            });
        }
    }

    /// Expand every argument the way the shell would (globs included).
    fn expand_all(&mut self, rest: &[Arg], scope: &Scope, what: &str) -> Option<Vec<String>> {
        let Some(cwd) = scope.cwd.clone() else {
            self.refuse(
                what,
                "an earlier `cd` goes to a folder the guard cannot resolve",
            );
            return None;
        };
        let mut out = Vec::new();
        for a in rest {
            match words::expand(&a.raw, self.home(), &cwd) {
                Ok(v) => out.extend(v),
                Err(Unresolved(why)) => {
                    self.refuse(what, format!("an argument {why}; write it literally"));
                    return None;
                }
            }
        }
        Some(out)
    }

    fn find(&mut self, program: &str, rest: &[Arg], scope: &mut Scope, what: &str) {
        // Arguments that are not literal only matter when find deletes; read
        // the literal ones first to see whether it does.
        let lits: Vec<Option<String>> = rest.iter().map(|a| self.lit(a).ok()).collect();
        let deletes = lits.iter().enumerate().any(|(i, l)| match l.as_deref() {
            Some("-delete") => true,
            Some("-exec" | "-execdir" | "-ok" | "-okdir") => lits
                .get(i + 1)
                .and_then(|n| n.as_deref())
                .is_some_and(|n| is_delete_program(basename(n))),
            _ => false,
        });
        let args = if deletes {
            match self.expand_all(rest, scope, what) {
                Some(a) => a,
                None => return,
            }
        } else {
            // Not a delete by itself; still read what its -exec runs.
            lits.iter().map(|l| l.clone().unwrap_or_default()).collect()
        };
        // Leading options, then starting paths, then the expression.
        let mut i = 0;
        let mut head = Vec::new();
        while i < args.len() {
            let a = &args[i];
            if matches!(
                a.as_str(),
                "-H" | "-L" | "-P" | "-E" | "-X" | "-s" | "-x" | "-d"
            ) || a.starts_with("-O")
            {
                head.push(a.clone());
                i += 1;
            } else if a == "-f" && i + 1 < args.len() {
                head.push(a.clone());
                head.push(args[i + 1].clone());
                i += 2;
            } else {
                break;
            }
        }
        while i < args.len()
            && !(args[i].starts_with('-') || args[i] == "(" || args[i] == "!" || args[i] == ")")
        {
            head.push(args[i].clone());
            i += 1;
        }
        let expr = &args[i..];
        let mut dry = Vec::new();
        let (mut has_delete, mut has_dash_delete, mut recursive) = (false, false, false);
        let mut j = 0;
        while j < expr.len() {
            let a = expr[j].as_str();
            match a {
                "-delete" => {
                    has_delete = true;
                    has_dash_delete = true;
                    dry.push("-print0".to_string());
                    j += 1;
                }
                "-exec" | "-execdir" | "-ok" | "-okdir" => {
                    let start = j + 1;
                    let mut end = start;
                    while end < expr.len() && expr[end] != ";" && expr[end] != "+" {
                        end += 1;
                    }
                    let cmd: Vec<String> = expr[start..end.min(expr.len())].to_vec();
                    let Some(cmd0) = cmd.first() else {
                        return self.refuse(what, format!("find {a} without a command"));
                    };
                    if is_delete_program(basename(cmd0)) {
                        if a.starts_with("-ok") {
                            return self
                                .refuse(what, format!("find {a} asks on the terminal; use -exec"));
                        }
                        has_delete = true;
                        if basename(cmd0) == "rm" {
                            recursive |= cmd[1..].iter().any(|o| {
                                o == "--recursive"
                                    || (o.starts_with('-')
                                        && !o.starts_with("--")
                                        && (o.contains('r') || o.contains('R')))
                            });
                        }
                        dry.push("-print0".to_string());
                    } else if deletes {
                        // Next to a delete: refused below.
                        dry.push("\u{0}other-exec".into());
                    } else {
                        // Another command: read it like a command line with
                        // `{}` as a placeholder argument (the arguments are
                        // one-to-one with `rest` here, no glob expanded).
                        let start_raw = rest.len() - expr.len() + start;
                        let end_raw = (rest.len() - expr.len() + end).min(rest.len());
                        let sub: Vec<Arg> = rest[start_raw..end_raw].to_vec();
                        let before = self.found.ops.len();
                        let mut s = scope.clone();
                        self.argv(&sub, &mut s, Stdin::Inherit, what);
                        if self.found.ops.len() > before {
                            self.found.ops.truncate(before);
                            return self.refuse(
                                what,
                                "find -exec runs a delete command with names the guard cannot list; list the paths with find first and delete them by name",
                            );
                        }
                        dry.push("\u{0}other-exec".into());
                    }
                    j = end + 1;
                }
                "-print" | "-print0" | "-ls" => {
                    dry.push("-true".into());
                    j += 1;
                }
                "-printf" => {
                    dry.push("-true".into());
                    j += 2;
                }
                "-fprint" | "-fprint0" | "-fls" | "-fprintf" => {
                    if deletes {
                        return self.refuse(
                            what,
                            format!("find {a} writes a file; the guard cannot run its dry run"),
                        );
                    }
                    j += if a == "-fprintf" { 3 } else { 2 };
                }
                _ => {
                    dry.push(a.to_string());
                    j += 1;
                }
            }
        }
        if !has_delete {
            return;
        }
        if dry.iter().any(|d| d.starts_with('\u{0}')) {
            return self.refuse(
                what,
                "find runs another -exec command next to the delete; the dry run would run it too. Split the command",
            );
        }
        let Some(cwd) = scope.cwd.clone() else {
            return self.refuse(
                what,
                "an earlier `cd` goes to a folder the guard cannot resolve",
            );
        };
        let mut dry_args = head;
        if has_dash_delete {
            dry_args.push("-depth".into());
        }
        dry_args.extend(dry);
        self.found.ops.push(Op::Find {
            program: program.to_string(),
            cwd,
            dry_args,
            recursive,
        });
    }

    fn xargs(&mut self, rest: &[Arg], scope: &mut Scope, stdin: Stdin, what: &str) {
        let mut spec = XargsSpec {
            null: false,
            delimiter: None,
            replace: None,
            eof: None,
            command: vec![],
        };
        let mut arg_file: Option<String> = None;
        let mut i = 0;
        while i < rest.len() {
            let t = match self.lit(&rest[i]) {
                Ok(t) => t,
                Err(why) => {
                    return self.refuse(what, format!("an xargs argument is not literal ({why})"))
                }
            };
            if !t.starts_with('-') || t == "-" {
                break;
            }
            let next = rest.get(i + 1).and_then(|a| self.lit(a).ok());
            match t.as_str() {
                "--" => {
                    i += 1;
                    break;
                }
                "-0" | "--null" => spec.null = true,
                "-d" => {
                    spec.delimiter = next.as_deref().and_then(delimiter);
                    i += 1;
                }
                "-I" => {
                    spec.replace = next.clone();
                    i += 1;
                }
                "-i" | "--replace" => spec.replace = Some("{}".into()),
                "-E" => {
                    spec.eof = next.clone();
                    i += 1;
                }
                "-a" => {
                    arg_file = next.clone();
                    i += 1;
                }
                "-n" | "-L" | "-P" | "-s" | "-l" => i += 1,
                "-r" | "--no-run-if-empty" | "-t" | "--verbose" | "-p" | "--interactive" | "-x"
                | "--exit" | "-o" | "--open-tty" => {}
                _ if t.starts_with("--delimiter=") => {
                    spec.delimiter = delimiter(&t["--delimiter=".len()..])
                }
                _ if t.starts_with("--replace=") => {
                    spec.replace = Some(t["--replace=".len()..].to_string())
                }
                _ if t.starts_with("--arg-file=") => {
                    arg_file = Some(t["--arg-file=".len()..].to_string())
                }
                _ if t.starts_with("--eof=") => spec.eof = Some(t["--eof=".len()..].to_string()),
                _ if t.starts_with("-I") => spec.replace = Some(t[2..].to_string()),
                _ if t.starts_with("-i") => spec.replace = Some(t[2..].to_string()),
                _ if t.starts_with("-e") => spec.eof = Some(t[2..].to_string()),
                _ if t.starts_with("-n")
                    || t.starts_with("-L")
                    || t.starts_with("-P")
                    || t.starts_with("-s")
                    || t.starts_with("--max-")
                    || t.starts_with("--process-slot-var") => {}
                _ => {
                    return self.refuse(
                        what,
                        format!("the xargs option {t} is not known to the guard"),
                    )
                }
            }
            i += 1;
        }
        let cmd = &rest[i..];
        let Some(first) = cmd.first() else { return };
        let name = match self.lit(first) {
            Ok(n) => n,
            Err(why) => {
                return self.refuse(
                    what,
                    format!("the command xargs runs is not literal ({why})"),
                )
            }
        };
        if !is_delete_program(basename(&name)) {
            // Another command: anything it deletes gets names the guard
            // cannot list from the command text.
            let before = (self.found.ops.len(), self.found.refusals.len());
            let mut s = scope.clone();
            self.argv(cmd, &mut s, Stdin::Inherit, what);
            if self.found.ops.len() > before.0 {
                self.found.ops.truncate(before.0);
                self.found.refusals.truncate(before.1);
                self.refuse(what, format!("xargs passes names to `{name}`, which deletes; write the names in the command"));
            }
            return;
        }
        let Some(command) = self.expand_all(cmd, scope, what) else {
            return;
        };
        spec.command = command;
        let Some(cwd) = scope.cwd.clone() else {
            return self.refuse(
                what,
                "an earlier `cd` goes to a folder the guard cannot resolve",
            );
        };
        if let Some(f) = arg_file {
            let p = words::absolute(&cwd, &f);
            return match std::fs::read(&p) {
                Ok(bytes) => self.found.ops.push(Op::Xargs {
                    cwd,
                    producers: vec![],
                    stdin: Some(bytes),
                    xargs: spec,
                }),
                Err(e) => self.refuse(what, format!("xargs -a {}: {e}", p.display())),
            };
        }
        match stdin {
            Stdin::Inherit => self.refuse(
                what,
                "xargs reads the names from the caller's input, which the guard cannot see",
            ),
            Stdin::Text(Ok(t)) => self.found.ops.push(Op::Xargs {
                cwd,
                producers: vec![],
                stdin: Some(t.into_bytes()),
                xargs: spec,
            }),
            Stdin::Text(Err(why)) => {
                self.refuse(what, format!("the input of xargs cannot be read: {why}"))
            }
            Stdin::File(p) => match std::fs::read(&p) {
                Ok(bytes) => self.found.ops.push(Op::Xargs {
                    cwd,
                    producers: vec![],
                    stdin: Some(bytes),
                    xargs: spec,
                }),
                Err(e) => self.refuse(
                    what,
                    format!("the input file of xargs {}: {e}", p.display()),
                ),
            },
            Stdin::Pipe(stages) => {
                let mut producers = Vec::new();
                for st in stages {
                    match self.producer(st, scope) {
                        Ok(argv) => producers.push(argv),
                        Err(why) => return self.refuse(what, why),
                    }
                }
                self.found.ops.push(Op::Xargs {
                    cwd,
                    producers,
                    stdin: None,
                    xargs: spec,
                });
            }
        }
    }

    /// A pipeline stage before `xargs rm`: the guard runs it to get the
    /// names, so it must be a known read-only program with literal words.
    fn producer(&self, c: &ast::Command, scope: &Scope) -> Result<Vec<String>, String> {
        let ast::Command::Simple(sc) = c else {
            return Err("the names xargs deletes come from a compound command; the guard runs only simple read-only commands to list them".into());
        };
        if sc.prefix.is_some() {
            return Err(format!(
                "`{sc}` before xargs has assignments or redirections"
            ));
        }
        let mut raws = Vec::new();
        if let Some(n) = &sc.word_or_name {
            raws.push(n.value.clone());
        }
        for item in sc.suffix.iter().flat_map(|s| s.0.iter()) {
            match item {
                ast::CommandPrefixOrSuffixItem::Word(w) => raws.push(w.value.clone()),
                ast::CommandPrefixOrSuffixItem::IoRedirect(ast::IoRedirect::File(
                    Some(2),
                    ast::IoFileRedirectKind::Write,
                    ast::IoFileRedirectTarget::Filename(w),
                )) if w.value == "/dev/null" => {}
                _ => {
                    return Err(format!(
                        "`{sc}` before xargs has redirections or substitutions"
                    ))
                }
            }
        }
        let cwd = scope
            .cwd
            .clone()
            .ok_or("an earlier `cd` goes to a folder the guard cannot resolve")?;
        let mut argv = Vec::new();
        for r in &raws {
            argv.extend(
                words::expand(r, self.home(), &cwd)
                    .map_err(|u| format!("`{sc}` before xargs: {}", u.0))?,
            );
        }
        let name = argv
            .first()
            .map(|n| basename(n).to_string())
            .unwrap_or_default();
        let ok = match name.as_str() {
            "ls" | "cat" | "echo" | "grep" | "egrep" | "fgrep" | "rg" | "head" | "tail"
            | "sort" | "uniq" | "cut" | "tr" | "printf" => true,
            "find" => !argv.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "-delete"
                        | "-exec"
                        | "-execdir"
                        | "-ok"
                        | "-okdir"
                        | "-fprint"
                        | "-fprint0"
                        | "-fls"
                        | "-fprintf"
                )
            }),
            "git" => {
                argv.get(1).is_some_and(|s| s == "ls-files")
                    || (argv.get(1).is_some_and(|s| s == "diff")
                        && argv.iter().any(|a| a == "--name-only"))
            }
            _ => false,
        };
        if !ok {
            return Err(format!(
                "the names xargs deletes come from `{sc}`; the guard runs only find, ls, cat, echo, printf, grep, rg, head, tail, sort, uniq, cut, tr and git ls-files to list them"
            ));
        }
        Ok(argv)
    }

    fn git(&mut self, program: &str, rest: &[Arg], scope: &Scope, what: &str) {
        let lits: Vec<Result<String, String>> = rest.iter().map(|a| self.lit(a)).collect();
        let destructive_word = |s: &str| matches!(s, "clean" | "reset" | "branch" | "push");
        let any_destructive = lits
            .iter()
            .any(|l| l.as_deref().is_ok_and(destructive_word));
        if !any_destructive {
            return;
        }
        let Some(mut cwd) = scope.cwd.clone() else {
            return self.refuse(
                what,
                "an earlier `cd` goes to a folder the guard cannot resolve",
            );
        };
        let mut global = Vec::new();
        let mut i = 0;
        let sub = loop {
            let Some(l) = lits.get(i) else { return };
            let t = match l {
                Ok(t) => t.clone(),
                Err(why) => {
                    return self.refuse(what, format!("a git argument is not literal ({why})"))
                }
            };
            match t.as_str() {
                "-C" => {
                    let Some(Ok(d)) = lits.get(i + 1) else {
                        return self.refuse(what, "git -C without a literal folder");
                    };
                    cwd = words::absolute(&cwd, d);
                    i += 2;
                }
                "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path" => {
                    let Some(Ok(v)) = lits.get(i + 1) else {
                        return self.refuse(what, format!("git {t} without a literal value"));
                    };
                    global.push(t.clone());
                    global.push(v.clone());
                    i += 2;
                }
                _ if t.starts_with("--git-dir=")
                    || t.starts_with("--work-tree=")
                    || t.starts_with("--namespace=") =>
                {
                    global.push(t.clone());
                    i += 1;
                }
                "--no-pager"
                | "-P"
                | "-p"
                | "--paginate"
                | "--bare"
                | "--no-replace-objects"
                | "--literal-pathspecs"
                | "--glob-pathspecs"
                | "--noglob-pathspecs"
                | "--icase-pathspecs"
                | "--no-optional-locks" => {
                    i += 1;
                }
                _ if t.starts_with('-') => {
                    return self.refuse(
                        what,
                        format!("the git option {t} is not known to the guard"),
                    )
                }
                _ => break t,
            }
        };
        let args: Vec<Arg> = rest[i + 1..].to_vec();
        match sub.as_str() {
            "clean" => {
                let Some(a) = self.expand_all(
                    &args,
                    &Scope {
                        cwd: Some(cwd.clone()),
                    },
                    what,
                ) else {
                    return;
                };
                let mut dry = vec!["clean".to_string(), "-n".to_string()];
                let mut after_dd = false;
                let mut k = 0;
                while k < a.len() {
                    let t = &a[k];
                    if after_dd {
                        dry.push(t.clone());
                    } else if t == "--" {
                        after_dd = true;
                        dry.push(t.clone());
                    } else if t == "-n" || t == "--dry-run" {
                        return; // the command is its own dry run
                    } else if t == "-i" || t == "--interactive" {
                        return self.refuse(
                            what,
                            "git clean -i asks on the terminal; use git clean with paths",
                        );
                    } else if t == "-f" || t == "--force" || t == "-q" || t == "--quiet" {
                    } else if t == "-e" || t == "--exclude" {
                        dry.push(t.clone());
                        if let Some(v) = a.get(k + 1) {
                            dry.push(v.clone());
                        }
                        k += 1;
                    } else if t.starts_with('-') && !t.starts_with("--") {
                        if t.contains('n') {
                            return;
                        }
                        if t.contains('i') {
                            return self.refuse(what, "git clean -i asks on the terminal");
                        }
                        let kept: String =
                            t[1..].chars().filter(|c| *c != 'f' && *c != 'q').collect();
                        if let Some(pos) = kept.find('e') {
                            // -e takes the rest of the cluster or the next word.
                            dry.push(format!("-{}", &kept[..=pos]));
                            if pos + 1 == kept.len() {
                                if let Some(v) = a.get(k + 1) {
                                    dry.push(v.clone());
                                }
                                k += 1;
                            }
                        } else if !kept.is_empty() {
                            dry.push(format!("-{kept}"));
                        }
                    } else {
                        dry.push(t.clone());
                    }
                    k += 1;
                }
                self.found.ops.push(Op::GitClean {
                    program: program.into(),
                    cwd,
                    global,
                    dry_args: dry,
                });
            }
            "reset" => {
                let mut hard = false;
                let mut target = None;
                for a in &args {
                    match self.lit(a) {
                        Ok(t) if t == "--hard" => hard = true,
                        Ok(t) if t == "--" => break,
                        Ok(t) if t.starts_with('-') => {}
                        Ok(t) => {
                            if target.is_none() {
                                target = Some(t)
                            }
                        }
                        Err(why) => {
                            return self.refuse(
                                what,
                                format!("a git reset argument is not literal ({why})"),
                            )
                        }
                    }
                }
                if hard {
                    self.found.ops.push(Op::GitResetHard {
                        program: program.into(),
                        cwd,
                        global,
                        target: target.unwrap_or_else(|| "HEAD".into()),
                    });
                }
            }
            "branch" => {
                let (mut big_d, mut delete, mut force, mut remote) = (false, false, false, false);
                let mut names = Vec::new();
                for a in &args {
                    let t = match self.lit(a) {
                        Ok(t) => t,
                        Err(why) => {
                            return self.refuse(
                                what,
                                format!("a git branch argument is not literal ({why})"),
                            )
                        }
                    };
                    match t.as_str() {
                        "--delete" => delete = true,
                        "--force" => force = true,
                        "--remotes" => remote = true,
                        _ if t.starts_with("--") => {}
                        _ if t.starts_with('-') => {
                            big_d |= t.contains('D');
                            delete |= t.contains('d');
                            force |= t.contains('f');
                            remote |= t.contains('r');
                        }
                        _ => names.push(t),
                    }
                }
                if big_d || (delete && force) {
                    self.found.ops.push(Op::GitBranchDelete {
                        program: program.into(),
                        cwd,
                        global,
                        names,
                        remote,
                    });
                }
            }
            "push" => {
                let mut flags = Vec::new();
                let mut positional = Vec::new();
                let mut k = 0;
                while k < args.len() {
                    let t = match self.lit(&args[k]) {
                        Ok(t) => t,
                        Err(why) => {
                            return self.refuse(
                                what,
                                format!("a git push argument is not literal ({why})"),
                            )
                        }
                    };
                    if matches!(
                        t.as_str(),
                        "-o" | "--push-option" | "--repo" | "--receive-pack" | "--exec"
                    ) {
                        k += 2;
                        continue;
                    }
                    let destructive = t == "--force"
                        || t.starts_with("--force-with-lease")
                        || t == "--force-if-includes"
                        || t == "--delete"
                        || t == "--mirror"
                        || t == "--prune"
                        || (t.starts_with('-')
                            && !t.starts_with("--")
                            && (t.contains('f') || t.contains('d')));
                    if destructive {
                        flags.push(t.clone());
                    } else if !t.starts_with('-') {
                        positional.push(t.clone());
                    }
                    k += 1;
                }
                let refspecs: Vec<String> = positional.iter().skip(1).cloned().collect();
                let forced_ref = refspecs
                    .iter()
                    .any(|r| r.starts_with('+') || r.starts_with(':'));
                if !flags.is_empty() || forced_ref {
                    let remote = positional
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "(the default remote)".into());
                    self.found.ops.push(Op::GitPush {
                        cwd,
                        remote,
                        refspecs,
                        flags,
                    });
                }
            }
            _ => {}
        }
    }

    fn docker(&mut self, program: &str, rest: &[Arg], scope: &Scope, what: &str) {
        let lits: Vec<Result<String, String>> = rest.iter().map(|a| self.lit(a)).collect();
        let interesting = lits.iter().any(|l| {
            l.as_deref()
                .is_ok_and(|s| matches!(s, "rm" | "rmi" | "remove" | "prune"))
        });
        if !interesting {
            return;
        }
        let mut global = Vec::new();
        let mut i = 0;
        let mut words_ = Vec::new();
        for l in &lits {
            match l {
                Ok(t) => words_.push(t.clone()),
                Err(why) => {
                    return self.refuse(what, format!("a docker argument is not literal ({why})"))
                }
            }
        }
        while i < words_.len() && words_[i].starts_with('-') {
            let t = &words_[i];
            let takes = matches!(
                t.as_str(),
                "-c" | "--context"
                    | "-H"
                    | "--host"
                    | "--config"
                    | "-l"
                    | "--log-level"
                    | "--tlscacert"
                    | "--tlscert"
                    | "--tlskey"
            );
            global.push(t.clone());
            if takes {
                if let Some(v) = words_.get(i + 1) {
                    global.push(v.clone());
                }
                i += 1;
            }
            i += 1;
        }
        let w = &words_[i..];
        let (group, action, tail): (&str, &str, &[String]) = match w {
            [a, tail @ ..] if a == "rm" => ("container", "rm", tail),
            [a, tail @ ..] if a == "rmi" => ("image", "rm", tail),
            [g, a, tail @ ..]
                if matches!(
                    g.as_str(),
                    "container" | "image" | "volume" | "network" | "system" | "builder" | "buildx"
                ) =>
            {
                (g.as_str(), a.as_str(), tail)
            }
            _ => return,
        };
        let names = |tail: &[String]| -> Vec<String> {
            tail.iter()
                .filter(|t| !t.starts_with('-'))
                .cloned()
                .collect()
        };
        let kind = match (group, action) {
            ("container", "rm" | "remove") => DockerKind::Containers {
                names: names(tail),
                volumes: tail.iter().any(|t| {
                    t == "--volumes"
                        || (t.starts_with('-') && !t.starts_with("--") && t.contains('v'))
                }),
            },
            ("image", "rm" | "remove") => DockerKind::Images { names: names(tail) },
            ("volume", "rm" | "remove") => DockerKind::Volumes { names: names(tail) },
            (g, "prune") => DockerKind::Prune {
                what: g.to_string(),
                args: tail.to_vec(),
            },
            _ => return,
        };
        let Some(cwd) = scope.cwd.clone() else {
            return self.refuse(
                what,
                "an earlier `cd` goes to a folder the guard cannot resolve",
            );
        };
        self.found.ops.push(Op::Docker {
            program: program.into(),
            cwd,
            global,
            kind,
        });
    }

    fn rsync(&mut self, program: &str, rest: &[Arg], scope: &Scope, what: &str) {
        let lits: Vec<Option<String>> = rest.iter().map(|a| self.lit(a).ok()).collect();
        let deletes = lits
            .iter()
            .flatten()
            .any(|t| t.starts_with("--del") || t.starts_with("--remove-s"));
        if !deletes {
            return;
        }
        let Some(args) = self.expand_all(rest, scope, what) else {
            return;
        };
        let cwd = scope.cwd.clone().expect("expand_all checked the folder");
        let with_arg = [
            "-e",
            "--rsh",
            "--exclude",
            "--include",
            "-f",
            "--filter",
            "--files-from",
            "--exclude-from",
            "--include-from",
            "--password-file",
            "--log-file",
            "--partial-dir",
            "-T",
            "--temp-dir",
            "--compare-dest",
            "--copy-dest",
            "--link-dest",
            "--backup-dir",
            "--suffix",
            "--chmod",
            "--chown",
            "--usermap",
            "--groupmap",
            "--timeout",
            "--contimeout",
            "--port",
            "--address",
            "--sockopts",
            "--out-format",
            "--log-file-format",
            "--max-size",
            "--min-size",
            "--max-delete",
            "--bwlimit",
            "-B",
            "--block-size",
            "--checksum-choice",
            "--compress-choice",
            "--compress-level",
            "--iconv",
            "--info",
            "--debug",
            "-M",
            "--remote-option",
        ];
        let mut positional = Vec::new();
        let mut remote_shell = false;
        let mut k = 0;
        while k < args.len() {
            let t = &args[k];
            if with_arg.contains(&t.as_str()) {
                remote_shell |= t == "-e" || t == "--rsh";
                k += 2;
                continue;
            }
            remote_shell |= t.starts_with("--rsh=");
            if !t.starts_with('-') {
                positional.push(t.clone());
            }
            k += 1;
        }
        let remote = remote_shell
            || positional.iter().any(|p| {
                p.starts_with("rsync://")
                    || p.split_once(':')
                        .is_some_and(|(host, _)| !host.is_empty() && !host.contains('/'))
            });
        if remote {
            return self.found.ops.push(Op::RsyncUnlisted {
                cwd,
                args,
                why: "an end of the transfer is on another machine".into(),
            });
        }
        if args.iter().any(|t| t.starts_with("--remove-s")) {
            return self.found.ops.push(Op::RsyncUnlisted {
                cwd,
                args,
                why:
                    "--remove-source-files deletes the sent files, which the dry run does not list"
                        .into(),
            });
        }
        let Some(dest) = positional.last() else {
            return;
        };
        let dest = words::absolute(&cwd, dest);
        let mut dry: Vec<String> = args
            .into_iter()
            .filter(|t| t != "-q" && t != "--quiet")
            .collect();
        dry.insert(0, "--itemize-changes".into());
        dry.insert(0, "--dry-run".into());
        self.found.ops.push(Op::Rsync {
            program: program.into(),
            cwd,
            args: dry,
            dest,
        });
    }

    /// The SQL text a client reads from its input.
    fn stdin_text(&self, stdin: &Stdin, scope: &Scope) -> Result<Option<String>, String> {
        match stdin {
            Stdin::Inherit => Ok(None),
            Stdin::Text(t) => t.clone().map(Some),
            Stdin::File(p) => std::fs::read_to_string(p)
                .map(Some)
                .map_err(|e| format!("{}: {e}", p.display())),
            Stdin::Pipe(stages) => {
                // Only `echo` with literal words and `cat <file>` are read.
                let [ast::Command::Simple(sc)] = stages else {
                    return Err("the input comes from a pipeline the guard does not run".into());
                };
                let argv = self.producer(&ast::Command::Simple(sc.clone()), scope)?;
                match basename(&argv[0]) {
                    "echo" => Ok(Some(argv[1..].join(" ") + "\n")),
                    "cat" if argv.len() > 1 => {
                        let cwd = scope.cwd.clone().ok_or("unknown folder")?;
                        let mut s = String::new();
                        for f in &argv[1..] {
                            let p = words::absolute(&cwd, f);
                            s.push_str(
                                &std::fs::read_to_string(&p)
                                    .map_err(|e| format!("{}: {e}", p.display()))?,
                            );
                        }
                        Ok(Some(s))
                    }
                    _ => Err(format!(
                        "the input comes from `{sc}`, which the guard does not read"
                    )),
                }
            }
        }
    }

    fn sqlite(&mut self, program: &str, rest: &[Arg], scope: &Scope, stdin: Stdin, what: &str) {
        let Some(cwd) = scope.cwd.clone() else {
            return self.refuse(
                what,
                "an earlier `cd` goes to a folder the guard cannot resolve",
            );
        };
        let mut inputs: Vec<String> = Vec::new();
        let mut positional = Vec::new();
        let mut readonly = false;
        let mut k = 0;
        while k < rest.len() {
            let t = match self.lit(&rest[k]) {
                Ok(t) => t,
                Err(why) => return self.refuse(what, format!("a sqlite3 argument is not literal ({why}); put the SQL in the command or in a quoted heredoc")),
            };
            let opt = t.trim_start_matches('-');
            if t.starts_with('-') && positional.is_empty() {
                match opt {
                    "cmd" => {
                        if let Some(Ok(v)) = rest.get(k + 1).map(|a| self.lit(a)) {
                            inputs.push(v);
                        }
                        k += 2;
                        continue;
                    }
                    "init" => {
                        if let Some(Ok(f)) = rest.get(k + 1).map(|a| self.lit(a)) {
                            match std::fs::read_to_string(words::absolute(&cwd, &f)) {
                                Ok(s) => inputs.push(s),
                                Err(e) => {
                                    return self.refuse(what, format!("sqlite3 -init {f}: {e}"))
                                }
                            }
                        }
                        k += 2;
                        continue;
                    }
                    "A" | "archive" => {
                        return self.refuse(what, "sqlite3 archive mode is not read by the guard")
                    }
                    "readonly" => readonly = true,
                    "separator" | "newline" | "nullvalue" | "vfs" | "mmap" | "maxsize"
                    | "escape" | "pagecache" | "lookaside" | "heap" | "zip" => {
                        k += 2;
                        continue;
                    }
                    _ => {}
                }
                k += 1;
                continue;
            }
            positional.push(t);
            k += 1;
        }
        let Some(db) = positional.first().cloned() else {
            return;
        };
        inputs.extend(positional[1..].iter().cloned());
        if positional.len() == 1 {
            match self.stdin_text(&stdin, scope) {
                Ok(Some(t)) => inputs.push(t),
                Ok(None) => {}
                Err(why) => {
                    return self
                        .refuse(what, format!("the SQL sqlite3 reads cannot be read: {why}"))
                }
            }
        }
        if readonly {
            return;
        }
        let mut statements = Vec::new();
        for input in &inputs {
            let (dots, sqltext) = sql::split_sqlite_input(input);
            for d in &dots {
                let cmd = d.split_whitespace().next().unwrap_or("");
                if matches!(
                    cmd,
                    ".read"
                        | ".shell"
                        | ".system"
                        | ".once"
                        | ".output"
                        | ".restore"
                        | ".open"
                        | ".import"
                ) {
                    return self.refuse(what, format!("the sqlite3 command {cmd} reads or writes outside the SQL the guard can see"));
                }
            }
            match sql::statements(&sqltext) {
                Ok(sts) => statements.extend(
                    sts.into_iter()
                        .filter(|s| s.deletes())
                        .map(|s| s.text.trim().to_string()),
                ),
                Err(e) => return self.refuse(what, format!("the SQL cannot be read ({e})")),
            }
        }
        if statements.is_empty() {
            return;
        }
        let db = words::absolute(&cwd, &db);
        self.found.ops.push(Op::Sqlite {
            program: program.into(),
            cwd,
            db,
            statements,
        });
    }

    fn psql(&mut self, program: &str, rest: &[Arg], scope: &Scope, stdin: Stdin, what: &str) {
        let Some(cwd) = scope.cwd.clone() else {
            return self.refuse(
                what,
                "an earlier `cd` goes to a folder the guard cannot resolve",
            );
        };
        let mut inputs = Vec::new();
        let mut args = Vec::new();
        let mut has_source = false;
        let mut k = 0;
        while k < rest.len() {
            let t = match self.lit(&rest[k]) {
                Ok(t) => t,
                Err(why) => {
                    return self.refuse(what, format!("a psql argument is not literal ({why})"))
                }
            };
            args.push(t.clone());
            let value = |k: usize| rest.get(k + 1).and_then(|a| self.lit(a).ok());
            if t == "-c" || t == "--command" {
                has_source = true;
                inputs.extend(value(k));
                k += 2;
                continue;
            }
            if let Some(v) = t.strip_prefix("--command=") {
                has_source = true;
                inputs.push(v.to_string());
            }
            let file = if t == "-f" || t == "--file" {
                k += 1;
                value(k - 1)
            } else {
                t.strip_prefix("--file=").map(str::to_string)
            };
            if let Some(f) = file {
                has_source = true;
                if f == "-" {
                    match self.stdin_text(&stdin, scope) {
                        Ok(Some(s)) => inputs.push(s),
                        Ok(None) => {}
                        Err(why) => {
                            return self
                                .refuse(what, format!("the SQL psql reads cannot be read: {why}"))
                        }
                    }
                } else {
                    match std::fs::read_to_string(words::absolute(&cwd, &f)) {
                        Ok(s) => inputs.push(s),
                        Err(e) => return self.refuse(what, format!("psql -f {f}: {e}")),
                    }
                }
            }
            k += 1;
        }
        if !has_source {
            match self.stdin_text(&stdin, scope) {
                Ok(Some(s)) => inputs.push(s),
                Ok(None) => {}
                Err(why) => {
                    return self.refuse(what, format!("the SQL psql reads cannot be read: {why}"))
                }
            }
        }
        let mut statements = Vec::new();
        for input in &inputs {
            for line in input.lines() {
                let l = line.trim_start();
                if l.starts_with("\\i") || l.starts_with("\\!") || l.starts_with("\\include") {
                    return self.refuse(what, "a psql meta-command runs a file or a shell command");
                }
            }
            match sql::statements(input) {
                Ok(sts) => statements.extend(
                    sts.into_iter()
                        .filter(|s| s.deletes())
                        .map(|s| s.text.trim().to_string()),
                ),
                Err(e) => return self.refuse(what, format!("the SQL cannot be read ({e})")),
            }
        }
        if !statements.is_empty() {
            self.found.ops.push(Op::ServerSql {
                client: program.into(),
                cwd,
                args,
                statements,
            });
        }
    }

    fn shell(&mut self, rest: &[Arg], scope: &Scope, stdin: Stdin, what: &str) {
        let mut has_c = false;
        let mut k = 0;
        while k < rest.len() {
            let t = match self.lit(&rest[k]) {
                Ok(t) => t,
                Err(why) => {
                    if has_c {
                        return self.refuse(what, format!("the shell code is not literal ({why})"));
                    }
                    return; // a script name that is a variable: a script (not read)
                }
            };
            if matches!(
                t.as_str(),
                "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file"
            ) {
                k += 2;
                continue;
            }
            if t == "--" {
                k += 1;
                break;
            }
            if (t.starts_with('-') || t.starts_with('+')) && t.len() > 1 && !t.starts_with("--") {
                has_c |= t.contains('c');
                k += 1;
                continue;
            }
            if t.starts_with("--") {
                k += 1;
                continue;
            }
            break;
        }
        if has_c {
            match rest.get(k).map(|a| self.lit(a)) {
                Some(Ok(code)) => self.nested(&code, scope, what),
                Some(Err(why)) => {
                    self.refuse(what, format!("the shell code is not literal ({why})"))
                }
                None => {}
            }
            return;
        }
        if k < rest.len() {
            return; // a script file: not read (ADR-041 layer 2 covers it)
        }
        match stdin {
            Stdin::Text(Ok(code)) => self.nested(&code, scope, what),
            Stdin::Text(Err(why)) => self.refuse(
                what,
                format!("the shell code on its input cannot be read: {why}"),
            ),
            Stdin::Pipe(_) | Stdin::File(_) => {
                // A script from a file or a program the guard does not run is
                // not read (layer 2 covers it).
                if let Ok(Some(code)) = self.stdin_text(&stdin, scope) {
                    self.nested(&code, scope, what)
                }
            }
            Stdin::Inherit => {}
        }
    }

    fn inline(&mut self, lang: Lang, rest: &[Arg], stdin: Stdin, what: &str) {
        let flags = lang.code_flags();
        let mut codes = Vec::new();
        let mut script = false;
        let mut k = 0;
        while k < rest.len() {
            let t = match self.lit(&rest[k]) {
                Ok(t) => t,
                Err(why) => {
                    if k > 0
                        && rest
                            .get(k - 1)
                            .and_then(|a| self.lit(a).ok())
                            .is_some_and(|p| flags.contains(&p.as_str()))
                    {
                        return self
                            .refuse(what, format!("the inline code is not literal ({why})"));
                    }
                    script = true;
                    break;
                }
            };
            if flags.contains(&t.as_str()) {
                match rest.get(k + 1).map(|a| self.lit(a)) {
                    Some(Ok(code)) => codes.push(code),
                    Some(Err(why)) => {
                        return self.refuse(what, format!("the inline code is not literal ({why})"))
                    }
                    None => {}
                }
                if lang == Lang::Python {
                    break; // the rest are arguments of the code
                }
                k += 2;
                continue;
            }
            if lang == Lang::Python && t.starts_with("-c") && t.len() > 2 {
                codes.push(t[2..].to_string());
                break;
            }
            if lang == Lang::Python && t == "-m" {
                script = true;
                break;
            }
            if t == "-" {
                break;
            }
            if t.starts_with('-') {
                k += 1;
                continue;
            }
            script = true;
            break;
        }
        if codes.is_empty() && !script {
            match stdin {
                Stdin::Text(Ok(code)) => codes.push(code),
                Stdin::Text(Err(why)) => {
                    return self
                        .refuse(what, format!("the code on its input cannot be read: {why}"))
                }
                _ => {}
            }
        }
        for code in codes {
            if let Some(call) = inline::delete_call(lang, &code) {
                self.refuse(
                    what,
                    format!("the inline code calls `{call}`, which can delete files or start a program; the guard cannot list what it deletes"),
                );
                return;
            }
        }
    }
}

fn delimiter(s: &str) -> Option<char> {
    match s {
        "\\n" => Some('\n'),
        "\\t" => Some('\t'),
        "\\0" => Some('\0'),
        _ => s.chars().next(),
    }
}
