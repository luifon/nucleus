//! Walks the parsed command and records every delete action (`Op`) and every
//! part the guard cannot read (`refusals`).
//!
//! The walker visits every part of the command that can run: each command of
//! a `&&`/`||`/`;`/`&` list, each pipeline stage, subshells (also `( (…) )`,
//! which the parser reads as arithmetic; finding H1), brace groups, the
//! bodies of `if`/`while`/`for`/`case`, functions where they are called
//! (finding H12), command substitutions, process substitutions, `trap` code,
//! sourced files, and the code of `sh -c`, `eval` and shell input when the
//! guard can read it exactly (finding H8).
//!
//! It follows `cd` only where the shell certainly runs it: a `cd` inside a
//! conditional, a loop, a `||` branch or a later `&&` step makes the folder
//! unknown after that construct, a `cd` in the background or in a subshell
//! changes nothing, and a `cd` in the last stage of a pipeline (which zsh
//! runs in the current shell) makes the folder unknown.
//!
//! Where the guard is not certain what the shell will do, it refuses: zsh
//! forms (`=cmd`, `noglob` is modelled), globs in a command name, wrappers it
//! does not resolve, shell options that change globbing, `git` settings that
//! change the repository, and steps earlier in the same command that can
//! change what a later delete removes (finding M2).

use crate::emulate;
use crate::find;
use crate::fsx;
use crate::gitro;
use crate::guarded::Guarded;
use crate::inline::{self, Lang, Source};
use crate::model::{DockerKind, Op, RefChange, XargsSpec};
use crate::overwrite::{Dest, Mode};
use crate::sql;
use crate::words::{self, Unresolved};
use brush_parser::ast;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub struct Env {
    pub home: PathBuf,
    /// The session's working folder (the hook input's `cwd`).
    pub cwd: PathBuf,
    /// The guard's own files, which no command may name (R2-M2).
    pub guarded: Guarded,
}

/// The form a single `rm`/`unlink`/`rmdir` with globs is re-sent in, with
/// each path written out (finding M3).
#[derive(Debug, Clone)]
pub struct GlobRewrite {
    pub command: String,
}

#[derive(Debug, Default)]
pub struct Found {
    pub ops: Vec<Op>,
    /// One line per part that cannot be read: `<command>: <reason>`.
    pub refusals: Vec<String>,
    pub glob_rewrite: Option<GlobRewrite>,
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
    let mut w = Walker::new(env, 0);
    w.src.push(command.chars().collect());
    let mut scope = Scope {
        cwd: Some(env.cwd.clone()),
    };
    w.program(&program, &mut scope);
    w.finish();
    w.found.glob_rewrite = glob_rewrite(&program, env);
    if w.found.glob_rewrite.is_some() && w.found.ops.len() != 1 {
        w.found.glob_rewrite = None;
    }
    Ok(w.found)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Scope {
    /// The folder commands run in; `None` when the guard cannot know it.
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

/// One argument: the raw word, or a process substitution.
#[derive(Clone, Debug)]
struct Arg {
    raw: String,
    procsub: bool,
}

impl Arg {
    fn word(raw: &str) -> Arg {
        Arg {
            raw: raw.to_string(),
            procsub: false,
        }
    }
}

/// Homebrew's GNU tools carry a `g` prefix (`grm`, `gfind`, `genv`).
const GNU_TOOLS: &[&str] = &[
    "rm", "rmdir", "unlink", "find", "xargs", "truncate", "env", "timeout", "nice", "nohup",
    "stdbuf", "chroot", "ls", "cat", "echo", "printf", "sort", "uniq", "head", "tail", "grep",
    "egrep", "fgrep", "cut", "tr", "sed", "awk", "mv", "cp", "ln", "install", "shred", "dd",
    "tee", "touch", "mkdir", "realpath", "readlink", "stat", "date", "du", "df", "wc", "test",
    "setsid", "flock", "ionice", "script", "watch", "parallel",
];

/// The program a command name runs: its last path component, without
/// Homebrew's `g` prefix.
pub fn program_name(name: &str) -> String {
    let b = name.rsplit('/').next().unwrap_or(name);
    if let Some(rest) = b.strip_prefix('g') {
        if GNU_TOOLS.contains(&rest) {
            return rest.to_string();
        }
    }
    b.to_string()
}

fn is_shell(name: &str) -> bool {
    matches!(name, "sh" | "bash" | "zsh" | "dash" | "ksh" | "mksh" | "yash" | "fish" | "csh" | "tcsh")
}

/// Commands that never write to the file system (with the exceptions their
/// handlers check), so they are not "earlier steps that change what a
/// delete removes".
const READ_ONLY: &[&str] = &[
    "ls", "cat", "echo", "printf", "pwd", "true", "false", ":", "test", "[", "grep", "egrep",
    "fgrep", "rg", "head", "tail", "wc", "cut", "tr", "which", "type", "whence", "where", "date",
    "printenv", "stat", "file", "du", "df", "ps", "sleep", "wait", "exit", "return", "shift",
    "basename", "dirname", "realpath", "readlink", "id", "whoami", "hostname", "uname", "tput",
    "seq", "jq", "diff", "cmp", "comm", "column", "fold", "nl", "od", "xxd", "hexdump", "md5",
    "md5sum", "shasum", "sha256sum", "sha1sum", "cksum", "less", "more", "nproc", "getconf",
    "locale", "pgrep", "lsof", "uptime", "w", "who", "groups", "read", "unset", "hash", "dirs",
    "history", "fc", "jobs", "bg", "fg", "disown", "let", "local", "declare", "typeset",
    "readonly", "export", "umask", "ulimit", "times", "caller", "mkdir", "touch", "tree",
    "fd", "bat", "open", "pbcopy", "pbpaste", "say", "osascript-lint",
];

const GIT_READ_ONLY: &[&str] = &[
    "status", "log", "show", "rev-parse", "ls-files", "ls-tree", "cat-file", "describe",
    "blame", "shortlog", "grep", "rev-list", "for-each-ref", "show-ref", "merge-base",
    "name-rev", "whatchanged", "help", "version", "var", "check-ignore", "check-attr",
    "count-objects", "fsck", "verify-commit", "verify-tag", "cherry", "range-diff",
];

/// Every git builtin command name (git 2.50). A name that is not here may be
/// an alias (looked up) or an external `git-<name>` program (a script).
const GIT_BUILTINS: &[&str] = &[
    "add", "am", "annotate", "apply", "archive", "bisect", "blame", "branch", "bugreport",
    "bundle", "cat-file", "check-attr", "check-ignore", "check-mailmap", "check-ref-format",
    "checkout", "checkout-index", "cherry", "cherry-pick", "clean", "clone", "column", "commit",
    "commit-graph", "commit-tree", "config", "count-objects", "credential", "describe", "diff",
    "diff-files", "diff-index", "diff-tree", "difftool", "fast-export", "fast-import", "fetch",
    "fetch-pack", "filter-branch", "fmt-merge-msg", "for-each-ref", "for-each-repo",
    "format-patch", "fsck", "gc", "grep", "hash-object", "help", "index-pack", "init",
    "interpret-trailers", "log", "ls-files", "ls-remote", "ls-tree", "mailinfo", "mailsplit",
    "maintenance", "merge", "merge-base", "merge-file", "merge-tree", "mergetool", "mktag",
    "mktree", "multi-pack-index", "mv", "name-rev", "notes", "pack-objects", "pack-refs",
    "prune", "prune-packed", "pull", "push", "range-diff", "read-tree", "rebase", "reflog",
    "remote", "repack", "replace", "rerere", "reset", "restore", "rev-list", "rev-parse",
    "revert", "rm", "send-pack", "shortlog", "show", "show-branch", "show-ref",
    "sparse-checkout", "stash", "status", "stripspace", "submodule", "switch", "symbolic-ref",
    "tag", "unpack-objects", "update-index", "update-ref", "update-server-info", "var",
    "verify-commit", "verify-pack", "verify-tag", "version", "whatchanged", "worktree",
    "write-tree", "backfill", "replay", "refs", "last-modified", "repo",
];

struct Walker<'e> {
    env: &'e Env,
    found: Found,
    depth: usize,
    /// The source text of the code being walked (for spans).
    src: Vec<Vec<char>>,
    /// Functions defined in the command, with the folder at definition.
    functions: BTreeMap<String, ast::FunctionBody>,
    called: BTreeSet<String>,
    /// A step that changes glob options (`setopt globdots`, `shopt -s …`).
    glob_opts: Option<String>,
    /// A step that sets a variable git reads (`GIT_DIR`, `export GIT_…`).
    git_env: Option<String>,
    /// Same for docker (`DOCKER_HOST`, `DOCKER_CONTEXT`).
    docker_env: Option<String>,
    /// Variables assigned for the current command only.
    cmd_env: Vec<String>,
    /// The first step seen that can write to the file system.
    writer: Option<String>,
    /// A delete runs in the background (`&`).
    async_ops: bool,
    /// zsh `noglob`: words of this command are not glob-expanded.
    noglob: bool,
    /// `command`/`builtin`: the next name is not a function.
    skip_functions: bool,
    /// Something earlier makes the shell's state unknown.
    unknown: Option<String>,
}

impl<'e> Walker<'e> {
    fn new(env: &'e Env, depth: usize) -> Self {
        Walker {
            env,
            found: Found::default(),
            depth,
            src: Vec::new(),
            functions: BTreeMap::new(),
            called: BTreeSet::new(),
            glob_opts: None,
            git_env: None,
            docker_env: None,
            cmd_env: Vec::new(),
            writer: None,
            async_ops: false,
            noglob: false,
            skip_functions: false,
            unknown: None,
        }
    }

    fn finish(&mut self) {
        // Functions defined and never called in a way the walker saw (for
        // example from `trap` text or `xargs`) are walked once where they
        // were defined.
        let uncalled: Vec<(String, ast::FunctionBody)> = self
            .functions
            .iter()
            .filter(|(n, _)| !self.called.contains(*n))
            .map(|(n, b)| (n.clone(), b.clone()))
            .collect();
        for (name, body) in uncalled {
            self.called.insert(name);
            let mut s = Scope { cwd: None };
            self.compound(&body.0, &mut s);
        }
        if let Some(o) = &self.glob_opts {
            if !self.found.ops.is_empty() {
                let o = o.clone();
                self.refuse(&o, "changes how the shell expands globs; the guard expands them with the default options. Run the delete as a command of its own");
            }
        }
        let mut seen = BTreeSet::new();
        self.found.refusals.retain(|r| seen.insert(r.clone()));
    }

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

    fn op(&mut self, op: Op, what: &str) {
        if let Some(u) = self.unknown.clone() {
            return self.refuse(what, format!("{u}, so the guard cannot tell what this deletes"));
        }
        if let Some(w) = self.writer.clone() {
            return self.refuse(
                what,
                format!("the earlier step `{w}` in the same command can change what this deletes; run the delete as a command of its own"),
            );
        }
        self.found.ops.push(op);
    }

    /// A step that can write to the file system.
    fn writer_step(&mut self, what: &str) {
        if self.async_ops {
            self.refuse(what, "runs while a delete started with `&` is still running; run them as separate commands");
        }
        if self.writer.is_none() {
            let w = what.trim();
            self.writer = Some(if w.chars().count() > 60 {
                format!("{}…", w.chars().take(60).collect::<String>())
            } else {
                w.to_string()
            });
        }
    }

    fn home(&self) -> &Path {
        &self.env.home
    }

    fn no_cwd(&mut self, what: &str) {
        self.refuse(
            what,
            "the guard cannot tell which folder this runs in (a `cd` it cannot follow comes before it)",
        );
    }

    /// Parse and walk shell code found inside the command, in `scope`.
    fn nested_in(&mut self, code: &str, scope: &mut Scope, what: &str) {
        if self.depth >= MAX_DEPTH {
            self.refuse(what, "the command nests shell code too deeply");
            return;
        }
        match parse(code) {
            Ok(program) => {
                self.depth += 1;
                self.src.push(code.chars().collect());
                self.program(&program, scope);
                self.src.pop();
                self.depth -= 1;
            }
            Err(e) => self.refuse(what, format!("the shell code inside it cannot be parsed ({e})")),
        }
    }

    /// Same, in a copy of the scope (a subshell, a substitution, `sh -c`).
    fn nested(&mut self, code: &str, scope: &Scope, what: &str) {
        let mut s = scope.clone();
        self.nested_in(code, &mut s, what);
    }

    /// Does `code` (on another machine or in a container) delete anything?
    fn probe_code(&self, code: &str) -> bool {
        let mut w = Walker::new(self.env, self.depth + 1);
        let mut s = Scope { cwd: None };
        w.nested_in(code, &mut s, code);
        w.finish();
        !w.found.ops.is_empty() || !w.found.refusals.is_empty()
    }

    fn program(&mut self, p: &ast::Program, scope: &mut Scope) {
        for cc in &p.complete_commands {
            self.list(cc, scope);
        }
    }

    fn list(&mut self, l: &ast::CompoundList, scope: &mut Scope) {
        for item in &l.0 {
            match item.1 {
                ast::SeparatorOperator::Sequence => self.and_or(&item.0, scope),
                ast::SeparatorOperator::Async => {
                    // A background job: its `cd` changes nothing here, and
                    // later steps run while it runs.
                    let before = self.found.ops.len();
                    let mut s = scope.clone();
                    self.and_or(&item.0, &mut s);
                    if self.found.ops.len() > before {
                        self.async_ops = true;
                    }
                }
            }
        }
    }

    fn and_or(&mut self, a: &ast::AndOrList, scope: &mut Scope) {
        let start = scope.cwd.clone();
        self.pipeline(&a.first, scope);
        let after_first = scope.cwd.clone();
        let mut running = scope.clone();
        let mut later_change = false;
        for next in &a.additional {
            match next {
                ast::AndOr::And(p) => {
                    let b = running.cwd.clone();
                    self.pipeline(p, &mut running);
                    later_change |= running.cwd != b;
                }
                ast::AndOr::Or(p) => {
                    // Runs when an earlier step failed: after a `cd`, the
                    // folder depends on which step failed.
                    let mut s = running.clone();
                    if after_first != start || later_change {
                        s.cwd = None;
                    }
                    self.pipeline(p, &mut s);
                    if s.cwd != running.cwd {
                        later_change = true;
                        running.cwd = None;
                    }
                }
            }
        }
        scope.cwd = if later_change {
            None
        } else if after_first != start {
            // A `cd` that fails leaves the folder unchanged for what follows.
            after_first.filter(|d| d.is_dir())
        } else {
            start
        };
    }

    fn pipeline(&mut self, p: &ast::Pipeline, scope: &mut Scope) {
        if p.seq.len() == 1 {
            self.command(&p.seq[0], scope, Stdin::Inherit);
            return;
        }
        // All stages run at the same time: a writer in one stage and a
        // delete in another cannot be ordered.
        let ops_before = self.found.ops.len();
        let writer_before = self.writer.is_some();
        let last = p.seq.len() - 1;
        for (i, cmd) in p.seq.iter().enumerate() {
            let mut s = scope.clone();
            let stdin = if i == 0 {
                Stdin::Inherit
            } else {
                Stdin::Pipe(&p.seq[..i])
            };
            self.command(cmd, &mut s, stdin);
            if i == last && s.cwd != scope.cwd {
                // zsh runs the last stage in the current shell.
                scope.cwd = None;
            }
        }
        if self.found.ops.len() > ops_before && !writer_before && self.writer.is_some() {
            let w = self.writer.clone().unwrap_or_default();
            self.found.ops.truncate(ops_before);
            self.refuse(&w, "runs in the same pipeline as a delete and can change what it deletes; run the delete as a command of its own");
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
                // Walked where it is called.
                let name = f.fname.value.clone();
                self.called.remove(&name);
                self.functions.insert(name, f.body.clone());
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

    fn call_function(&mut self, name: &str, scope: &mut Scope, what: &str) {
        if self.depth >= MAX_DEPTH {
            return self.refuse(what, "the command calls functions too deeply");
        }
        let Some(body) = self.functions.get(name).cloned() else { return };
        self.called.insert(name.to_string());
        self.depth += 1;
        if let Some(r) = &body.1 {
            for io in &r.0 {
                self.redirect(io, scope, what);
            }
        }
        // A function runs in the current shell: its `cd` stays.
        self.compound(&body.0, scope);
        self.depth -= 1;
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
            self.refuse(text, "a command substitution inside an arithmetic expression");
        }
    }

    /// `((…))` as bash reads it: arithmetic when the text starts with `((`,
    /// ends with `))` and is an arithmetic expression; otherwise nested
    /// subshells (`( (rm x) )`, `((rm x) )`).
    fn arithmetic_or_subshell(&mut self, a: &ast::ArithmeticCommand, scope: &Scope) {
        let text: Option<String> = self.src.last().and_then(|chars| {
            let (s, e) = (a.loc.start.index, a.loc.end.index);
            (s < e && e <= chars.len()).then(|| chars[s..e].iter().collect())
        });
        let is_arith = brush_parser::arithmetic::parse(&a.expr.value).is_ok();
        let shape_ok = text
            .as_deref()
            .is_none_or(|t| t.starts_with("((") && t.trim_end().ends_with("))"));
        if is_arith && shape_ok {
            return self.arithmetic(&a.expr.value);
        }
        let inner = match &text {
            Some(t) => {
                let t = t.trim();
                t.strip_prefix('(')
                    .and_then(|x| x.strip_suffix(')'))
                    .unwrap_or(t)
                    .to_string()
            }
            None => format!("({})", a.expr.value),
        };
        match parse(&inner) {
            Ok(_) => self.nested(&inner, scope, &inner),
            Err(e) => self.refuse(&inner, format!("neither an arithmetic expression nor a subshell the guard can parse ({e})")),
        }
    }

    fn compound(&mut self, c: &ast::CompoundCommand, scope: &mut Scope) {
        use ast::CompoundCommand as C;
        let before = scope.cwd.clone();
        match c {
            C::Arithmetic(a) => self.arithmetic_or_subshell(a, scope),
            C::ArithmeticForClause(f) => {
                for e in [&f.initializer, &f.condition, &f.updater]
                    .into_iter()
                    .flatten()
                {
                    self.arithmetic(&e.value);
                }
                self.loop_body(&f.body.list, scope);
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
                self.loop_body(&f.body.list, scope);
            }
            C::CaseClause(cc) => {
                self.word_substitutions(&cc.value.value, scope);
                let mut changed = false;
                for item in &cc.cases {
                    for p in &item.patterns {
                        self.word_substitutions(&p.value, scope);
                    }
                    if let Some(l) = &item.cmd {
                        let mut s = scope.clone();
                        self.list(l, &mut s);
                        changed |= s.cwd != before;
                    }
                }
                if changed {
                    scope.cwd = None;
                }
            }
            C::IfClause(i) => {
                // The condition runs; the branches may not.
                let mut cond = scope.clone();
                self.list(&i.condition, &mut cond);
                let mut changed = cond.cwd != before;
                let mut s = cond.clone();
                self.list(&i.then, &mut s);
                changed |= s.cwd != before;
                for e in i.elses.iter().flatten() {
                    let mut s = cond.clone();
                    if let Some(c2) = &e.condition {
                        self.list(c2, &mut s);
                    }
                    self.list(&e.body, &mut s);
                    changed |= s.cwd != before;
                }
                if changed {
                    scope.cwd = None;
                }
            }
            C::WhileClause(w) | C::UntilClause(w) => {
                let mut s = scope.clone();
                self.list(&w.0, &mut s);
                let mut changed = s.cwd != before;
                self.loop_body(&w.1.list, &mut s);
                changed |= s.cwd != before;
                // The condition runs again after the body.
                self.list(&w.0, &mut s);
                if changed || s.cwd != before {
                    scope.cwd = None;
                }
            }
            C::Coprocess(cp) => {
                let mut inner = scope.clone();
                self.command(&cp.body, &mut inner, Stdin::Inherit);
            }
        }
    }

    /// A loop body runs any number of times: it is walked twice, so a step
    /// late in the body counts as earlier than a delete in the next round.
    fn loop_body(&mut self, body: &ast::CompoundList, scope: &mut Scope) {
        let before = scope.cwd.clone();
        let mut s = scope.clone();
        self.list(body, &mut s);
        let first = s.cwd.clone();
        self.list(body, &mut s);
        if first != before || s.cwd != before {
            scope.cwd = None;
        }
    }

    /// Walk the command substitutions inside one word.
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

    /// A redirection: record truncation of an existing file, a new file as a
    /// writer, walk process substitutions and expanding heredocs.
    fn redirect(&mut self, io: &ast::IoRedirect, scope: &Scope, what: &str) {
        use ast::{IoFileRedirectKind as K, IoFileRedirectTarget as T, IoRedirect as R};
        let (target, how, appends): (Option<&ast::Word>, &'static str, bool) = match io {
            R::File(_, K::Write | K::Clobber, T::Filename(w)) => (Some(w), "> redirection", false),
            R::File(_, K::ReadAndWrite, T::Filename(w)) => (Some(w), "<> redirection", false),
            R::File(_, K::Append, T::Filename(w)) => (Some(w), ">> redirection", true),
            R::File(_, K::DuplicateOutput, T::Duplicate(w)) => {
                // `>&file` (not a descriptor number and not `-`) writes a file.
                let v = w.value.trim_end_matches('-');
                let is_file = !v.is_empty() && !v.chars().all(|c| c.is_ascii_digit());
                (is_file.then_some(w), "> redirection", false)
            }
            R::OutputAndError(w, append) => (Some(w), "> redirection", *append),
            R::File(_, _, T::ProcessSubstitution(_, sub)) => {
                let mut inner = scope.clone();
                self.list(&sub.list, &mut inner);
                (None, "", false)
            }
            R::File(_, _, T::Filename(w)) | R::HereString(_, w) => {
                self.word_substitutions(&w.value, scope);
                (None, "", false)
            }
            R::HereDocument(_, doc) => {
                if doc.requires_expansion {
                    self.heredoc_substitutions(&doc.doc.value, scope);
                }
                (None, "", false)
            }
            _ => (None, "", false),
        };
        let Some(w) = target else { return };
        self.word_substitutions(&w.value, scope);
        let parsed = match words::parse(&w.value, self.home()) {
            Ok(p) => p,
            Err(Unresolved(why)) => {
                self.refuse(what, format!("the redirection target {why}; write the file name literally"));
                return;
            }
        };
        if parsed.has_glob() && !self.noglob {
            self.refuse(what, "the redirection target is a glob; write the file name literally");
            return;
        }
        let text = parsed.text();
        if text.starts_with("/dev/") {
            return;
        }
        let Some(cwd) = scope.cwd.clone() else {
            return self.no_cwd(what);
        };
        if let Some(why) = self.guarded_path(&cwd, &text) {
            return self.refuse(what, format!("the redirection target {text} {why}; the guard refuses commands that write its own files"));
        }
        if fsx::process_relative(&cwd, &text) {
            return self.refuse(what, format!("the redirection target {text} goes through /proc or /dev/fd, which name another file in the guard's process than in the command's; write the real path"));
        }
        let t = fsx::resolve(&cwd, &text);
        let existing = std::fs::metadata(t.followed())
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false);
        if !existing {
            if std::fs::symlink_metadata(t.followed()).is_err() {
                self.writer_step(what); // creates a file
            }
            return;
        }
        if appends {
            return;
        }
        self.op(Op::Truncate { targets: vec![t], how }, what);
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
        let mut args: Vec<Arg> = Vec::new();
        let mut stdin = pipe_stdin;
        // (item, is in the prefix)
        let mut items: Vec<(&ast::CommandPrefixOrSuffixItem, bool)> = Vec::new();
        if let Some(p) = &sc.prefix {
            items.extend(p.0.iter().map(|i| (i, true)));
        }
        if let Some(n) = &sc.word_or_name {
            args.push(Arg::word(&n.value));
        }
        if let Some(s) = &sc.suffix {
            items.extend(s.0.iter().map(|i| (i, false)));
        }
        let mut assigned = Vec::new();
        for (item, in_prefix) in &items {
            use ast::CommandPrefixOrSuffixItem as I;
            match item {
                I::Word(w) => args.push(Arg::word(&w.value)),
                I::AssignmentWord(a, w) => {
                    if *in_prefix {
                        assigned.push(a.name.to_string());
                    } else {
                        // An argument of `export`, `alias`, `local`, …
                        args.push(Arg::word(&w.value));
                    }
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
                }
                I::ProcessSubstitution(_, sub) => {
                    let mut inner = scope.clone();
                    self.list(&sub.list, &mut inner);
                    args.push(Arg {
                        raw: format!("<({})", sub.list),
                        procsub: true,
                    });
                }
                I::IoRedirect(io) => {
                    self.redirect(io, scope, &what);
                    use ast::{IoFileRedirectKind as K, IoFileRedirectTarget as T, IoRedirect as R};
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
                                (Ok(t), Some(cwd)) => stdin = Stdin::File(fsx::opened(cwd, &t)),
                                (Err(u), _) => stdin = Stdin::Text(Err(u.0)),
                                (_, None) => stdin = Stdin::Text(Err("unknown folder".into())),
                            }
                        }
                        R::File(None | Some(0), K::Read, T::ProcessSubstitution(..)) => {
                            stdin = Stdin::Text(Err("its input is a process substitution".into()))
                        }
                        _ => {}
                    }
                }
            }
        }
        for a in &args {
            if !a.procsub {
                self.word_substitutions(&a.raw, scope);
            }
        }
        if args.is_empty() {
            // Assignments only: they change the shell's variables.
            for name in assigned {
                self.note_env(&name, &what, true);
            }
            return;
        }
        self.guarded_words(&args, scope, &what);
        let saved = std::mem::take(&mut self.cmd_env);
        for name in &assigned {
            self.note_env(name, &what, false);
        }
        self.argv(&args, scope, stdin, &what);
        self.cmd_env = saved;
        self.noglob = false;
        self.skip_functions = false;
    }

    /// Why `text` (a path written in folder `cwd`) is one of the guard's own
    /// files, checked as written, through symlinks, and with the last
    /// component followed (R2-M2).
    fn guarded_path(&self, cwd: &Path, text: &str) -> Option<&'static str> {
        let g = &self.env.guarded;
        let t = fsx::resolve(cwd, text);
        g.hit(&t.lexical)
            .or_else(|| g.hit(&t.real))
            .or_else(|| g.hit(&t.followed()))
    }

    /// Refuse a command whose words name one of the guard's own files
    /// (R2-M2). The program's own name is not checked (running the
    /// installed hook changes nothing), and programs that only read files
    /// may name them. A word `--opt=path` or `of=path` is checked after the
    /// `=` too; a glob is checked by its folder.
    fn guarded_words(&mut self, args: &[Arg], scope: &Scope, what: &str) {
        let Some(first) = args.first() else { return };
        let name = self.lit(first).map(|n| program_name(&n)).unwrap_or_default();
        if READ_ONLY.contains(&name.as_str()) && name != "hash" {
            return;
        }
        if name == "git" {
            let sub = self.lits(&args[1..]).into_iter().flatten().find(|t| !t.starts_with('-'));
            if sub.is_some_and(|s| GIT_READ_ONLY.contains(&s.as_str()) || matches!(s.as_str(), "diff" | "add" | "commit")) {
                return;
            }
        }
        let cwd = scope.cwd.clone();
        // `cp settings.json ~/.claude/`: a folder operand and a file name
        // that together name a guarded file.
        let mut folders: Vec<PathBuf> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for a in &args[1..] {
            if a.procsub {
                continue;
            }
            let Ok(t) = self.lit(a) else { continue };
            let base = match (&cwd, t.starts_with('/')) {
                (Some(d), _) => d.clone(),
                (None, true) => PathBuf::from("/"),
                (None, false) => continue,
            };
            let f = fsx::resolve(&base, &t).followed();
            if f.is_dir() {
                folders.push(f);
            }
            if let Some(n) = Path::new(&t).file_name() {
                names.push(n.to_string_lossy().into_owned());
            }
        }
        for d in &folders {
            for n in &names {
                if let Some(why) = self.env.guarded.hit(&d.join(n)) {
                    let p = d.join(n);
                    return self.refuse(what, format!("{} {why}; the guard refuses commands that change its own files. Ask the operator to make this change", p.display()));
                }
            }
        }
        for a in &args[1..] {
            if a.procsub {
                continue;
            }
            let Ok(parsed) = words::parse(&a.raw, self.home()) else { continue };
            let text = parsed.text();
            let mut cands = vec![text.clone()];
            if let Some((_, v)) = text.split_once('=') {
                cands.push(v.to_string());
            }
            for c in cands {
                if c.is_empty() {
                    continue;
                }
                let base = match (&cwd, c.starts_with('/')) {
                    (Some(d), _) => d.clone(),
                    (None, true) => PathBuf::from("/"),
                    (None, false) => continue,
                };
                let why = if parsed.has_glob() && !self.noglob {
                    let dir = match c.rfind('/') {
                        Some(0) => "/".to_string(),
                        Some(i) => c[..i].to_string(),
                        None => ".".to_string(),
                    };
                    if dir.contains(['*', '?', '[']) {
                        None
                    } else {
                        let t = fsx::resolve(&base, &dir);
                        self.env
                            .guarded
                            .hit_dir(&t.lexical)
                            .or_else(|| self.env.guarded.hit_dir(&t.followed()))
                    }
                } else {
                    self.guarded_path(&base, &c)
                };
                if let Some(why) = why {
                    return self.refuse(what, format!("{c} {why}; the guard refuses commands that change its own files. Ask the operator to make this change"));
                }
            }
        }
    }

    /// A variable assignment: `persistent` for `export`/plain assignments
    /// (the rest of the command), else for this command only.
    fn note_env(&mut self, name: &str, what: &str, persistent: bool) {
        let git = name.starts_with("GIT_");
        let docker = name.starts_with("DOCKER_");
        if persistent {
            if git && self.git_env.is_none() {
                self.git_env = Some(what.to_string());
            }
            if docker && self.docker_env.is_none() {
                self.docker_env = Some(what.to_string());
            }
        } else if git || docker {
            self.cmd_env.push(name.to_string());
        }
    }

    fn git_env_problem(&self) -> Option<String> {
        if let Some(w) = &self.git_env {
            return Some(format!("`{w}` sets a variable git reads"));
        }
        self.cmd_env
            .iter()
            .find(|n| n.starts_with("GIT_"))
            .map(|n| format!("{n} is set for this git command"))
    }

    fn lit(&self, a: &Arg) -> Result<String, String> {
        if a.procsub {
            return Err("a process substitution".into());
        }
        words::literal(&a.raw, self.home()).map_err(|u| u.0)
    }

    fn lits(&self, args: &[Arg]) -> Vec<Result<String, String>> {
        args.iter().map(|a| self.lit(a)).collect()
    }

    /// Dispatch one command line (already split into words).
    fn argv(&mut self, args: &[Arg], scope: &mut Scope, stdin: Stdin, what: &str) {
        if args[0].procsub {
            return self.refuse(what, "the command name is a process substitution");
        }
        let parsed = match words::parse(&args[0].raw, self.home()) {
            Ok(p) => p,
            Err(Unresolved(why)) => {
                return self.refuse(what, format!("the command name is not literal ({why}), so the guard cannot tell what runs"));
            }
        };
        if parsed.has_glob() && !self.noglob {
            return self.refuse(what, "the command name contains a glob, which the shell expands to a program the guard does not know");
        }
        let name = parsed.text();
        if !self.skip_functions && self.functions.contains_key(&name) {
            return self.call_function(&name, scope, what);
        }
        self.skip_functions = false;
        let rest = &args[1..];
        let base = program_name(&name);
        // GNU option rules: Homebrew's `g` prefix, or any system but macOS.
        let gnu = name.rsplit('/').next() != Some(base.as_str()) || !cfg!(target_os = "macos");
        match base.as_str() {
            "sudo" | "doas" | "env" | "command" | "builtin" | "exec" | "nohup" | "time" | "nice"
            | "timeout" | "stdbuf" | "noglob" | "nocorrect" | "-" | "arch" | "caffeinate"
            | "script" | "xcrun" | "chroot" | "setsid" | "flock" | "ionice" | "unbuffer"
            | "watch" | "su" | "busybox" | "toybox" | "repeat" | "taskpolicy" | "sandbox-exec"
            | "parallel" | "run0" | "systemd-run" | "firejail" | "strace" | "ltrace" | "dtruss"
            | "valgrind" | "chrt" | "taskset" | "numactl" | "prlimit" | "torsocks" | "proxychains"
            | "proxychains4" | "fakeroot" | "nsenter" | "unshare" | "runuser" | "sg" => {
                self.wrapper(&base, rest, scope, stdin, what)
            }
            "cd" | "pushd" | "chdir" => self.cd(rest, scope, what),
            "popd" => scope.cwd = None,
            "set" | "setopt" | "unsetopt" | "shopt" | "emulate" | "enable" | "disable" => {
                self.shell_options(&base, rest, what)
            }
            "export" | "declare" | "typeset" | "local" | "readonly" => {
                for a in rest {
                    if let Ok(t) = self.lit(a) {
                        if let Some((n, _)) = t.split_once('=') {
                            self.note_env(n, what, true);
                        }
                    }
                }
            }
            "alias" => {
                if rest.iter().any(|a| self.lit(a).map(|t| t.contains('=')).unwrap_or(true)) {
                    self.refuse(what, "an alias defined in the command can turn a later word into a delete; define it in a separate command");
                }
            }
            "source" | "." => self.source(rest, scope, stdin, what),
            "eval" => {
                let mut parts = Vec::new();
                for a in rest {
                    match self.lit(a) {
                        Ok(t) => parts.push(t),
                        Err(why) => {
                            return self.refuse(what, format!("eval of text that is not literal ({why})"))
                        }
                    }
                }
                // eval runs in the current shell: a `cd` in it stays.
                self.nested_in(&parts.join(" "), scope, what);
            }
            "trap" => {
                if let Some(code) = rest.first() {
                    match self.lit(code) {
                        Ok(c) if c != "-" && !c.starts_with('-') => self.nested(&c, scope, what),
                        Ok(_) => {}
                        Err(why) => self.refuse(what, format!("trap code that is not literal ({why})")),
                    }
                }
            }
            "nucleus" => {
                self.nucleus(rest, scope, what);
                self.writer_step(what);
            }
            "rm" => self.rm(rest, scope, what),
            "rmdir" => self.rmdir(rest, scope, what),
            "unlink" => self.unlink(rest, scope, what),
            "truncate" => self.truncate(rest, scope, what),
            "tee" => self.tee(rest, scope, what),
            "find" => self.find(&name, rest, scope, what),
            "xargs" => self.xargs(rest, scope, stdin, what),
            "git" => self.git(rest, scope, what),
            "docker" | "podman" | "nerdctl" => self.docker(rest, scope, what),
            "docker-compose" | "podman-compose" => self.compose(rest, what),
            "kubectl" | "oc" => self.kubectl(rest, what),
            "rsync" | "openrsync" => self.rsync(rest, scope, what),
            "sqlite3" => self.sqlite(rest, scope, stdin, what),
            "psql" => self.psql(rest, scope, stdin, what),
            "mysql" | "mariadb" => self.mysql(rest, scope, stdin, what),
            "mongosh" | "mongo" => self.mongo(rest, scope, stdin, what),
            "redis-cli" | "valkey-cli" => self.redis(rest, scope, stdin, what),
            "dropdb" | "dropuser" => {
                self.op(Op::External { line: what.trim().to_string(), why: "a database on a server".into() }, what)
            }
            "ssh" => self.ssh(rest, what),
            n if is_shell(n) => self.shell(n, rest, scope, stdin, what),
            "sort" => {
                if rest.iter().any(|a| self.lit(a).is_ok_and(|t| t == "-o" || t.starts_with("-o") || t.starts_with("--output"))) {
                    self.writer_step(what);
                }
            }
            "uniq" => {
                let operands = rest.iter().filter(|a| self.lit(a).is_ok_and(|t| !t.starts_with('-'))).count();
                if operands > 1 {
                    self.writer_step(what);
                }
            }
            "sed" => self.sed(gnu, rest, scope, what),
            "mv" | "cp" | "install" => self.copy_move(&base, gnu, rest, scope, what),
            "dd" => self.dd(rest, scope, what),
            "sponge" => self.sponge(rest, scope, what),
            "hash" if rest.iter().any(|a| self.lit(a).map(|t| t.starts_with("-p") || t.contains('=')).unwrap_or(true)) => {
                self.refuse(what, "`hash -p` / `hash name=path` maps a command name to another program; run the program by its own name")
            }
            n if READ_ONLY.contains(&n) => {}
            n => {
                if let Some(lang) = Lang::for_program(n) {
                    self.inline(lang, rest, scope, stdin, what);
                    if matches!(lang, Lang::Perl | Lang::Ruby) || matches!(n, "gawk" | "awk") {
                        self.inplace(lang, rest, scope, what);
                    }
                }
                self.writer_step(what);
            }
        }
    }

    fn nucleus(&mut self, args: &[Arg], scope: &Scope, what: &str) {
        let [command, subcommand, rest @ ..] = args else { return };
        if self.lit(command).as_deref() != Ok("reminders") || self.lit(subcommand).as_deref() != Ok("add") {
            return;
        }
        let mut args = rest.iter();
        while let Some(arg) = args.next() {
            if let Ok(flag) = self.lit(arg) {
                let code = match flag.as_str() {
                    "--" => break,
                    "--condition" | "--fallback-cmd" => args.next().map(|arg| self.lit(arg)),
                    _ => flag.strip_prefix("--condition=").or_else(|| flag.strip_prefix("--fallback-cmd=")).map(|code| Ok(code.to_owned())),
                };
                match code {
                    Some(Ok(code)) => self.nested(&code, scope, what),
                    Some(Err(why)) => self.refuse(what, format!("reminder command is not literal ({why})")),
                    None => {}
                }
            } else if arg.raw.starts_with("--condition=") || arg.raw.starts_with("--fallback-cmd=") {
                self.refuse(what, "reminder command is not literal");
            }
        }
    }

    fn cd(&mut self, rest: &[Arg], scope: &mut Scope, what: &str) {
        let mut physical = false;
        let mut target = None;
        for a in rest {
            match self.lit(a) {
                Ok(t) if t == "-P" => physical = true,
                Ok(t) if matches!(t.as_str(), "-L" | "-e" | "-@" | "-q" | "-s") => {}
                Ok(t) if t == "--" => {}
                other => {
                    target = Some(other);
                    break;
                }
            }
        }
        scope.cwd = match (target, &scope.cwd) {
            (None, _) => Some(self.env.home.clone()),
            // A folder under /proc or /dev/fd is the guard's, not the shell's.
            (Some(Ok(t)), Some(cwd)) if fsx::process_relative(cwd, &t) => None,
            (Some(Ok(t)), Some(cwd)) if t != "-" => Some(fsx::cd_target(cwd, &t, physical)),
            (Some(Ok(t)), None) if t.starts_with('/') && fsx::process_relative(Path::new("/"), &t) => None,
            (Some(Ok(t)), None) if t.starts_with('/') => Some(fsx::cd_target(Path::new("/"), &t, physical)),
            _ => None,
        };
        let _ = what;
    }

    fn shell_options(&mut self, name: &str, rest: &[Arg], what: &str) {
        let changes_glob = match name {
            "set" => {
                // Options that do not change how words expand.
                let mut changes = false;
                let mut k = 0;
                while k < rest.len() {
                    let t = self.lit(&rest[k]).unwrap_or_default();
                    if t == "-o" || t == "+o" {
                        let v = rest.get(k + 1).and_then(|a| self.lit(a).ok()).unwrap_or_default();
                        if !matches!(v.as_str(), "pipefail" | "errexit" | "nounset" | "xtrace" | "verbose" | "noclobber" | "") {
                            changes = true;
                        }
                        k += 2;
                        continue;
                    }
                    if t == "--" {
                        break;
                    }
                    if (t.starts_with('-') || t.starts_with('+')) && t.len() > 1 {
                        // `-euo pipefail`: a cluster that ends with `o`
                        // takes the option name from the next word.
                        let letters = t[1..].strip_suffix('o').unwrap_or(&t[1..]);
                        if letters.chars().any(|c| !"euxvCh".contains(c)) {
                            changes = true;
                        }
                        if t.ends_with('o') {
                            let v = rest.get(k + 1).and_then(|a| self.lit(a).ok()).unwrap_or_default();
                            if !matches!(v.as_str(), "pipefail" | "errexit" | "nounset" | "xtrace" | "verbose" | "noclobber") {
                                changes = true;
                            }
                            k += 1;
                        }
                    } else {
                        break; // positional parameters
                    }
                    k += 1;
                }
                changes
            }
            _ => true,
        };
        if changes_glob && self.glob_opts.is_none() {
            self.glob_opts = Some(what.to_string());
        }
    }

    fn source(&mut self, rest: &[Arg], scope: &mut Scope, stdin: Stdin, what: &str) {
        let Some(first) = rest.first() else { return };
        let file = match self.lit(first) {
            Ok(f) => f,
            Err(why) => return self.refuse(what, format!("the sourced file is not literal ({why}), so the guard cannot read the code")),
        };
        if file == "/dev/stdin" || file == "-" {
            return match self.input_text(&stdin, scope) {
                Ok(Some(code)) => self.nested_in(&String::from_utf8_lossy(&code), scope, what),
                Ok(None) => self.refuse(what, "the sourced code comes from the caller's input, which the guard cannot see"),
                Err(why) => self.refuse(what, format!("the sourced code cannot be read: {why}")),
            };
        }
        if file.starts_with("/dev/") {
            return self.refuse(what, format!("the sourced code comes from {file}, which the guard cannot read"));
        }
        let Some(cwd) = scope.cwd.clone() else {
            return self.no_cwd(what);
        };
        let p = fsx::opened(&cwd, &file);
        if !file.contains('/') && !p.exists() {
            // The shell searches PATH for it.
            self.unknown = Some(format!("`{what}` reads a file from PATH"));
            return;
        }
        match fsx::read_regular_string(&p) {
            Ok(code) => match parse(&code) {
                Ok(_) => self.nested_in(&code, scope, what),
                Err(_) => {
                    self.unknown = Some(format!("`{what}` sources code the guard cannot parse"));
                }
            },
            Err(e) => self.unknown = Some(format!("`{what}`: {e}")),
        }
    }

    /// Wrappers: programs that run the rest of their arguments as a command.
    fn wrapper(&mut self, name: &str, rest: &[Arg], scope: &mut Scope, stdin: Stdin, what: &str) {
        let lits = self.lits(rest);
        let get = |i: usize| lits.get(i).and_then(|r| r.as_ref().ok()).map(String::as_str);
        // Options that take a value, per wrapper.
        let valued: &[&str] = match name {
            "sudo" => &["-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-U", "-T", "-R", "--user", "--group", "--chdir", "--prompt", "--host", "--role", "--type", "--other-user", "--close-from", "--chroot", "--command-timeout"],
            "doas" => &["-u", "-C"],
            "env" => &["-u", "--unset", "-P"],
            "nice" => &["-n", "--adjustment"],
            "timeout" => &["-s", "--signal", "-k", "--kill-after"],
            "exec" => &["-a"],
            "stdbuf" => &["-i", "-o", "-e", "--input", "--output", "--error"],
            "arch" => &["-arch", "-e", "-d"],
            "caffeinate" => &["-t", "-w"],
            "script" => &["-t", "-T", "-F", "-E", "-I", "-O", "-B", "-m"],
            "xcrun" => &["--sdk", "-sdk", "--toolchain", "-toolchain"],
            "flock" => &["-w", "--timeout", "-E", "--conflict-exit-code"],
            "ionice" => &["-c", "--class", "-n", "--classdata", "-p", "--pid", "-P", "--pgid", "-u", "--uid"],
            "taskpolicy" => &["-c", "-d", "-g", "-t", "-l", "-p"],
            "sandbox-exec" => &["-f", "-n", "-p", "-D"],
            "watch" => &["-n", "--interval", "-d", "--differences", "-q", "--equexit", "-s", "--shell"],
            "setsid" => &[],
            "chrt" | "taskset" | "numactl" | "prlimit" | "nsenter" | "unshare" => &[],
            "runuser" | "sg" | "su" => &["-u", "--user", "-g", "--group", "-G", "--supp-group", "-s", "--shell", "-w", "--whitelist-environment"],
            _ => &[],
        };
        match name {
            "busybox" | "toybox" => {
                if rest.is_empty() {
                    return;
                }
                if get(0).is_some_and(|a| a.starts_with('-')) {
                    return;
                }
                return self.argv(rest, scope, stdin, what);
            }
            "noglob" => {
                self.noglob = true;
                if !rest.is_empty() {
                    self.argv(rest, scope, stdin, what);
                }
                return;
            }
            "nocorrect" | "-" => {
                if !rest.is_empty() {
                    self.argv(rest, scope, stdin, what);
                }
                return;
            }
            "command" | "builtin" => {
                self.skip_functions = true;
                let mut i = 0;
                while let Some(a) = get(i) {
                    match a {
                        "-v" | "-V" => return, // only looks the name up
                        "-p" => i += 1,
                        "--" => {
                            i += 1;
                            break;
                        }
                        _ => break,
                    }
                }
                if i < rest.len() {
                    if lits[i].is_err() {
                        return self.refuse(what, format!("`{name}` runs a name that is not literal"));
                    }
                    self.argv(&rest[i..], scope, stdin, what);
                }
                return;
            }
            "repeat" => {
                if rest.len() > 1 {
                    self.loop_args(&rest[1..], scope, what);
                }
                return;
            }
            "parallel" => {
                // The command template before `:::`, as shell code.
                let end = lits.iter().position(|l| l.as_deref().is_ok_and(|s| s.starts_with(":::") || s == "::::")).unwrap_or(lits.len());
                let mut words_ = Vec::new();
                for l in &lits[..end] {
                    match l {
                        Ok(t) if t.starts_with('-') && words_.is_empty() => {}
                        Ok(t) => words_.push(t.clone()),
                        Err(_) => return self.refuse(what, "parallel runs a command that is not literal"),
                    }
                }
                if self.probe_code(&words_.join(" ").replace("{}", "x")) {
                    self.refuse(what, "parallel runs a delete with names the guard does not list; write the names in the command");
                }
                self.writer_step(what);
                return;
            }
            "chroot" | "nsenter" | "unshare" => {
                let text: Vec<String> = lits.iter().map(|l| l.clone().unwrap_or_else(|_| "?".into())).collect();
                if self.probe_code(&text.join(" ")) {
                    self.refuse(what, format!("`{name}` changes the root folder or the namespace, so the guard cannot tell what the paths name"));
                }
                self.writer_step(what);
                return;
            }
            "watch" => {
                let mut i = 0;
                while let Some(a) = get(i) {
                    if valued.contains(&a) {
                        i += 2;
                    } else if a.starts_with('-') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                let mut code = Vec::new();
                for l in &lits[i.min(lits.len())..] {
                    match l {
                        Ok(t) => code.push(t.clone()),
                        Err(_) => return self.refuse(what, "watch runs code that is not literal"),
                    }
                }
                self.loop_code(&code.join(" "), scope, what);
                return;
            }
            "su" | "runuser" | "sg" => {
                // `-c CODE` runs shell code; otherwise an interactive shell.
                let mut i = 0;
                while let Some(a) = get(i) {
                    if a == "-c" || a == "--command" {
                        return match lits.get(i + 1) {
                            Some(Ok(code)) => {
                                let mut s = Scope { cwd: None };
                                self.nested_in(code, &mut s, what);
                            }
                            _ => self.refuse(what, format!("`{name} -c` with code that is not literal")),
                        };
                    }
                    i += 1;
                }
                if name == "sg" && rest.len() > 1 {
                    return self.refuse(what, "sg runs a command the guard does not read");
                }
                return;
            }
            "script" => {
                // BSD: script [opts] [file [command …]]; util-linux: -c CODE.
                let mut i = 0;
                while let Some(a) = get(i) {
                    if a == "-c" || a == "--command" {
                        return match lits.get(i + 1) {
                            Some(Ok(code)) => self.nested(code, scope, what),
                            _ => self.refuse(what, "script -c with code that is not literal"),
                        };
                    }
                    if valued.contains(&a) {
                        i += 2;
                    } else if a.starts_with('-') && a.len() > 1 {
                        i += 1;
                    } else {
                        break;
                    }
                }
                let append = lits[..i.min(lits.len())].iter().any(|l| l.as_deref().is_ok_and(|s| s.starts_with('-') && !s.starts_with("--") && s.contains('a')));
                if i < rest.len() {
                    // The transcript file is truncated unless -a.
                    if !append {
                        let mut tr = vec![rest[i].clone()];
                        if let Some(paths) = self.targets(&mut tr, scope, what) {
                            self.op(Op::Truncate { targets: paths, how: "script transcript" }, what);
                        }
                    }
                    if i + 1 < rest.len() {
                        self.argv(&rest[i + 1..], scope, stdin, what);
                    }
                }
                return;
            }
            "flock" => {
                let mut i = 0;
                while let Some(a) = get(i) {
                    if valued.contains(&a) {
                        i += 2;
                    } else if a.starts_with('-') && a.len() > 1 {
                        i += 1;
                    } else {
                        break;
                    }
                }
                // The lock file, then `-c CODE` or a command.
                i += 1;
                if get(i) == Some("-c") || get(i) == Some("--command") {
                    return match lits.get(i + 1) {
                        Some(Ok(code)) => self.nested(code, scope, what),
                        _ => self.refuse(what, "flock -c with code that is not literal"),
                    };
                }
                if i < rest.len() {
                    self.argv(&rest[i..], scope, stdin, what);
                }
                return;
            }
            "xcrun" => {
                let mut i = 0;
                while let Some(a) = get(i) {
                    match a {
                        "-f" | "--find" | "--show-sdk-path" | "--show-sdk-version" | "--show-sdk-platform-path" | "--show-sdk-platform-version" | "--show-toolchain-path" => return,
                        _ if valued.contains(&a) => i += 2,
                        _ if a.starts_with('-') => i += 1,
                        _ => break,
                    }
                }
                if i < rest.len() {
                    self.argv(&rest[i..], scope, stdin, what);
                }
                return;
            }
            _ => {}
        }
        let mut i = 0;
        loop {
            let Some(a) = lits.get(i) else { return };
            let Ok(a) = a else {
                return self.refuse(what, format!("`{name}` has an argument that is not literal, so the guard cannot tell what runs"));
            };
            if a == "--" {
                i += 1;
                break;
            }
            if name == "env" {
                if !a.starts_with('-') && a.contains('=') {
                    let var = a.split('=').next().unwrap_or("");
                    self.note_env(var, what, false);
                    i += 1;
                    continue;
                }
                if a.starts_with('-') && a.len() > 1 {
                    let known = matches!(a.as_str(), "-i" | "-0" | "-v" | "--ignore-environment" | "--null" | "--debug" | "-") || valued.contains(&a.as_str()) || a.starts_with("--unset=");
                    if !known {
                        return self.refuse(what, format!("the env option {a} is not read by the guard; write the command directly"));
                    }
                }
                if a == "-" {
                    i += 1;
                    continue;
                }
            }
            if name == "arch" && a.starts_with('-') && a.len() > 1 {
                i += if valued.contains(&a.as_str()) { 2 } else { 1 };
                continue;
            }
            if name == "sudo" && (a == "-s" || a == "-i" || a == "--shell" || a == "--login") {
                i += 1;
                continue;
            }
            if a.starts_with('-') && a.len() > 1 {
                i += if valued.contains(&a.as_str()) { 2 } else { 1 };
                continue;
            }
            if name == "nice" && a.starts_with('-') {
                i += 1;
                continue;
            }
            break;
        }
        if matches!(name, "timeout") {
            // The duration.
            if get(i).is_some() {
                i += 1;
            }
        }
        if matches!(name, "chrt" | "taskset") {
            // A priority or a CPU mask before the command.
            if get(i).is_some() {
                i += 1;
            }
        }
        if i >= rest.len() {
            return;
        }
        self.argv(&rest[i..], scope, stdin, what);
    }

    /// `repeat N cmd`: the command runs N times.
    fn loop_args(&mut self, cmd: &[Arg], scope: &mut Scope, what: &str) {
        for _ in 0..2 {
            let mut s = scope.clone();
            self.argv(cmd, &mut s, Stdin::Inherit, what);
        }
    }

    fn loop_code(&mut self, code: &str, scope: &Scope, what: &str) {
        for _ in 0..2 {
            self.nested(code, scope, what);
        }
    }

    /// Literal, glob-expanded operands resolved against the folder, or a
    /// refusal.
    fn targets(&mut self, raws: &mut [Arg], scope: &Scope, what: &str) -> Option<Vec<fsx::Target>> {
        let Some(cwd) = scope.cwd.clone() else {
            self.no_cwd(what);
            return None;
        };
        let mut out = Vec::new();
        for a in raws.iter() {
            if a.procsub {
                self.refuse(what, "an operand is a process substitution");
                return None;
            }
            let expanded = words::parse(&a.raw, self.home()).and_then(|p| p.expand(&cwd, self.noglob));
            match expanded {
                Ok(list) => {
                    if let Some(p) = list.iter().find(|s| fsx::process_relative(&cwd, s)) {
                        self.refuse(what, format!("{p} goes through /proc or /dev/fd, which name another file in the guard's process than in the command's; write the real path"));
                        return None;
                    }
                    out.extend(list.iter().map(|s| fsx::resolve(&cwd, s)))
                }
                Err(Unresolved(why)) => {
                    self.refuse(what, format!("an operand {why}; write the paths literally (globs are fine)"));
                    return None;
                }
            }
        }
        Some(out)
    }

    /// Split options from operands for rm-style programs (options may come
    /// after operands, as GNU tools accept; `--` ends options).
    fn split_options(&self, rest: &[Arg]) -> (Vec<String>, Vec<Arg>) {
        let mut opts = Vec::new();
        let mut operands = Vec::new();
        let mut ended = false;
        for a in rest {
            if ended {
                operands.push(a.clone());
                continue;
            }
            let Ok(t) = self.lit(a) else {
                operands.push(a.clone());
                continue;
            };
            if t == "--" {
                ended = true;
            } else if t.starts_with('-') && t.len() > 1 {
                opts.push(t);
            } else {
                operands.push(a.clone());
            }
        }
        (opts, operands)
    }

    fn rm(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        let (opts, mut raws) = self.split_options(rest);
        let (mut recursive, mut empty_dirs) = (false, false);
        for o in &opts {
            if let Some(long) = o.strip_prefix("--") {
                match long.split('=').next().unwrap_or("") {
                    "recursive" => recursive = true,
                    "dir" => empty_dirs = true,
                    "force" | "interactive" | "verbose" | "one-file-system" | "preserve-root"
                    | "no-preserve-root" => {}
                    _ => return self.refuse(what, format!("the rm option {o} is not known to the guard")),
                }
                continue;
            }
            for c in o[1..].chars() {
                match c {
                    'r' | 'R' => recursive = true,
                    'd' => empty_dirs = true,
                    'f' | 'i' | 'I' | 'v' | 'P' | 'W' | 'x' => {}
                    _ => return self.refuse(what, format!("the rm option -{c} is not known to the guard")),
                }
            }
        }
        if let Some(targets) = self.targets(&mut raws, scope, what) {
            self.op(Op::Rm { targets, recursive, empty_dirs }, what);
        }
    }

    fn rmdir(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        let (opts, mut raws) = self.split_options(rest);
        let parents = opts
            .iter()
            .any(|o| o == "--parents" || (!o.starts_with("--") && o.contains('p')));
        if let Some(targets) = self.targets(&mut raws, scope, what) {
            self.op(Op::Rmdir { targets, parents }, what);
        }
    }

    fn unlink(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        let (_, mut raws) = self.split_options(rest);
        if let Some(targets) = self.targets(&mut raws, scope, what) {
            for target in targets {
                self.op(Op::Unlink { target }, what);
            }
        }
    }

    fn truncate(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        let mut raws = Vec::new();
        let mut i = 0;
        while i < rest.len() {
            match self.lit(&rest[i]) {
                Ok(t) if matches!(t.as_str(), "-s" | "-r" | "--size" | "--reference" | "-o") => {
                    i += 2;
                    continue;
                }
                Ok(t) if t.starts_with('-') && t.len() > 1 => {
                    i += 1;
                    continue;
                }
                _ => raws.push(rest[i].clone()),
            }
            i += 1;
        }
        if let Some(targets) = self.targets(&mut raws, scope, what) {
            self.op(Op::Truncate { targets, how: "truncate" }, what);
        }
    }

    /// `tee FILE…` truncates each existing file (not with `-a`).
    fn tee(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        let (opts, mut raws) = self.split_options(rest);
        if opts.iter().any(|o| o == "-a" || o == "--append" || (!o.starts_with("--") && o.contains('a'))) || raws.is_empty() {
            if !raws.is_empty() {
                self.writer_step(what);
            }
            return;
        }
        raws.retain(|a| self.lit(a).map(|t| !t.starts_with("/dev/")).unwrap_or(true));
        if let Some(targets) = self.targets(&mut raws, scope, what) {
            let (existing, new): (Vec<_>, Vec<_>) = targets
                .into_iter()
                .partition(|t| std::fs::metadata(t.followed()).map(|m| m.is_file() && m.len() > 0).unwrap_or(false));
            if !new.is_empty() {
                self.writer_step(what);
            }
            if !existing.is_empty() {
                self.op(Op::Truncate { targets: existing, how: "tee" }, what);
            }
        }
    }

    /// Expand every argument the way the shell would (globs included).
    fn expand_all(&mut self, rest: &[Arg], scope: &Scope, what: &str) -> Option<Vec<String>> {
        let Some(cwd) = scope.cwd.clone() else {
            self.no_cwd(what);
            return None;
        };
        let mut out = Vec::new();
        for a in rest {
            if a.procsub {
                self.refuse(what, "an argument is a process substitution");
                return None;
            }
            match words::parse(&a.raw, self.home()).and_then(|p| p.expand(&cwd, self.noglob)) {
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
        let lits: Vec<Option<String>> = rest.iter().map(|a| self.lit(a).ok()).collect();
        let deletes = lits.iter().enumerate().any(|(i, l)| match l.as_deref() {
            Some("-delete") => true,
            Some("-exec" | "-execdir" | "-ok" | "-okdir") => lits
                .get(i + 1)
                .and_then(|n| n.as_deref())
                .is_some_and(|n| find::is_delete_program(&program_name(n))),
            _ => false,
        });
        let writes = lits.iter().any(|l| matches!(l.as_deref(), Some("-fprint" | "-fprint0" | "-fls" | "-fprintf")));
        if !deletes {
            // Not a delete by itself; read what its -exec runs.
            let mut j = 0;
            while j < rest.len() {
                if matches!(lits[j].as_deref(), Some("-exec" | "-execdir" | "-ok" | "-okdir")) {
                    let start = j + 1;
                    let mut end = start;
                    while end < rest.len() && !matches!(lits[end].as_deref(), Some(";" | "+")) {
                        end += 1;
                    }
                    if start < end {
                        let sub: Vec<Arg> = rest[start..end].to_vec();
                        let before = self.found.ops.len();
                        let mut s = scope.clone();
                        self.argv(&sub, &mut s, Stdin::Inherit, what);
                        if self.found.ops.len() > before {
                            self.found.ops.truncate(before);
                            return self.refuse(what, "find -exec runs a delete command with names the guard cannot list; list the paths with find first and delete them by name");
                        }
                    }
                    j = end;
                }
                j += 1;
            }
            if writes {
                self.writer_step(what);
            }
            return;
        }
        if writes {
            return self.refuse(what, "find writes a file (-fprint, -fls) next to the delete");
        }
        let Some(args) = self.expand_all(rest, scope, what) else {
            return;
        };
        let cwd = scope.cwd.clone().expect("expand_all checked the folder");
        let flavor = find::Flavor::for_program(program.rsplit('/').next() == Some("gfind"));
        match find::parse(&args, flavor, &cwd) {
            Ok(spec) => self.op(Op::Find { cwd, spec: Box::new(spec) }, what),
            Err(why) => self.op(
                Op::Unlisted {
                    what: what.trim().to_string(),
                    why: format!("the guard's find does not read {why}"),
                },
                what,
            ),
        }
    }

    /// The input a command reads, computed by the guard (never by running
    /// the earlier stages).
    fn input_text(&self, stdin: &Stdin, scope: &Scope) -> Result<Option<Vec<u8>>, String> {
        match stdin {
            Stdin::Inherit => Ok(None),
            Stdin::Text(t) => t.clone().map(|s| Some(s.into_bytes())),
            Stdin::File(p) => fsx::read_regular(p).map(Some),
            Stdin::Pipe(stages) => {
                let cwd = scope.cwd.clone().ok_or("the guard cannot tell which folder this runs in")?;
                let mut argvs = Vec::new();
                for st in *stages {
                    argvs.push(self.producer_argv(st, &cwd)?);
                }
                emulate::pipeline(&argvs, &cwd, None).map(|o| Some(o.bytes))
            }
        }
    }

    /// A pipeline stage the guard computes: a simple command with literal
    /// words, no assignments and no redirections other than `2>/dev/null`.
    fn producer_argv(&self, c: &ast::Command, cwd: &Path) -> Result<Vec<String>, String> {
        let ast::Command::Simple(sc) = c else {
            return Err(format!("the input comes from `{c}`, a compound command the guard does not compute"));
        };
        if sc.prefix.is_some() {
            return Err(format!("`{sc}` has assignments or redirections"));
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
                _ => return Err(format!("`{sc}` has redirections or substitutions the guard does not compute")),
            }
        }
        let mut argv = Vec::new();
        for (i, r) in raws.iter().enumerate() {
            let p = words::parse(r, self.home()).map_err(|u| format!("`{sc}`: {}", u.0))?;
            if i == 0 && p.has_glob() {
                return Err(format!("`{sc}`: the command name contains a glob"));
            }
            argv.extend(p.expand(cwd, false).map_err(|u| format!("`{sc}`: {}", u.0))?);
        }
        Ok(argv)
    }

    fn xargs(&mut self, rest: &[Arg], scope: &mut Scope, stdin: Stdin, what: &str) {
        let mut spec = XargsSpec {
            null: false,
            delimiter: None,
            replace: None,
            eof: None,
            no_run_if_empty: false,
            command: vec![],
        };
        let mut arg_file: Option<String> = None;
        let mut i = 0;
        while i < rest.len() {
            let t = match self.lit(&rest[i]) {
                Ok(t) => t,
                Err(why) => return self.refuse(what, format!("an xargs argument is not literal ({why})")),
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
                    match next.as_deref().map(delimiter) {
                        Some(Some(c)) => spec.delimiter = Some(c),
                        _ => return self.refuse(what, "the xargs -d delimiter is not one character or an escape the guard decodes"),
                    }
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
                "-r" | "--no-run-if-empty" => spec.no_run_if_empty = true,
                "-t" | "--verbose" | "-p" | "--interactive" | "-x" | "--exit" | "-o" | "--open-tty" => {}
                _ if t.starts_with("--delimiter=") => match delimiter(&t["--delimiter=".len()..]) {
                    Some(c) => spec.delimiter = Some(c),
                    None => return self.refuse(what, "the xargs --delimiter value is not one character or an escape the guard decodes"),
                },
                _ if t.starts_with("--replace=") => spec.replace = Some(t["--replace=".len()..].to_string()),
                _ if t.starts_with("--arg-file=") => arg_file = Some(t["--arg-file=".len()..].to_string()),
                _ if t.starts_with("--eof=") => spec.eof = Some(t["--eof=".len()..].to_string()),
                _ if t.starts_with("-I") => spec.replace = Some(t[2..].to_string()),
                _ if t.starts_with("-i") => spec.replace = Some(t[2..].to_string()),
                _ if t.starts_with("-e") => spec.eof = Some(t[2..].to_string()),
                _ if t.starts_with("-n") || t.starts_with("-L") || t.starts_with("-P") || t.starts_with("-s")
                    || t.starts_with("--max-") || t.starts_with("--process-slot-var") => {}
                _ => return self.refuse(what, format!("the xargs option {t} is not known to the guard")),
            }
            i += 1;
        }
        let cmd = &rest[i..];
        let Some(first) = cmd.first() else { return };
        let name = match self.lit(first) {
            Ok(n) => n,
            Err(why) => return self.refuse(what, format!("the command xargs runs is not literal ({why})")),
        };
        if !find::is_delete_program(&program_name(&name)) {
            // Another command: anything it deletes gets names the guard
            // cannot list from the command text.
            // Walk it with one placeholder name appended, as xargs runs it.
            let before = (self.found.ops.len(), self.found.refusals.len());
            let mut s = scope.clone();
            let mut sub = cmd.to_vec();
            sub.push(Arg::word("xargs-item"));
            self.argv(&sub, &mut s, Stdin::Inherit, what);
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
            return self.no_cwd(what);
        };
        let input = if let Some(f) = arg_file {
            fsx::read_regular(&fsx::opened(&cwd, &f)).map(Some)
        } else {
            self.input_text(&stdin, scope)
        };
        match input {
            Ok(Some(bytes)) => self.op(Op::Xargs { cwd, input: bytes, xargs: spec }, what),
            Ok(None) => self.refuse(what, "xargs reads the names from the caller's input, which the guard cannot see"),
            Err(why) => self.refuse(what, format!("the names xargs deletes cannot be computed: {why}")),
        }
    }

    // ---- git --------------------------------------------------------------

    fn git(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        self.git_depth(rest, scope, what, 0);
    }

    fn git_depth(&mut self, rest: &[Arg], scope: &Scope, what: &str, alias_depth: usize) {
        let lits = self.lits(rest);
        let Some(mut cwd) = scope.cwd.clone() else {
            // Read-only use is fine anywhere; a delete needs the folder.
            let sub = lits.iter().flatten().find(|t| !t.starts_with('-'));
            if sub.is_some_and(|s| GIT_READ_ONLY.contains(&s.as_str())) {
                return;
            }
            return self.no_cwd(what);
        };
        let mut config_changed: Option<String> = None;
        let mut i = 0;
        let sub = loop {
            let Some(l) = lits.get(i) else { return };
            let t = match l {
                Ok(t) => t.clone(),
                Err(why) => return self.refuse(what, format!("a git argument is not literal ({why})")),
            };
            match t.as_str() {
                "-C" => {
                    let Some(Ok(d)) = lits.get(i + 1) else {
                        return self.refuse(what, "git -C without a literal folder");
                    };
                    if fsx::process_relative(&cwd, d) {
                        return self.refuse(what, format!("git -C {d} goes through /proc or /dev/fd, which name another folder in the guard's process than in the command's; write the real path"));
                    }
                    // chdir(2) resolves the folder physically (R2-H6).
                    cwd = fsx::cd_target(&cwd, d, true);
                    i += 2;
                }
                "-c" => {
                    let Some(Ok(v)) = lits.get(i + 1) else {
                        return self.refuse(what, "git -c without a literal value");
                    };
                    if v.to_ascii_lowercase().starts_with("alias.") {
                        return self.refuse(what, "git -c alias.… defines a command the guard does not read; run it without the alias");
                    }
                    config_changed = Some(format!("git -c {v}"));
                    i += 2;
                }
                _ if t.starts_with("--config-env") => {
                    config_changed = Some(t.clone());
                    i += if t.contains('=') { 1 } else { 2 };
                }
                "--git-dir" | "--work-tree" | "--namespace" | "--exec-path" | "--super-prefix" => {
                    config_changed = Some(format!("git {t}"));
                    i += 2;
                }
                _ if t.starts_with("--git-dir=") || t.starts_with("--work-tree=") || t.starts_with("--namespace=")
                    || t.starts_with("--exec-path") || t.starts_with("--super-prefix=") || t == "--bare" => {
                    config_changed = Some(format!("git {t}"));
                    i += 1;
                }
                "--no-pager" | "-P" | "-p" | "--paginate" | "--no-replace-objects" | "--literal-pathspecs"
                | "--glob-pathspecs" | "--noglob-pathspecs" | "--icase-pathspecs" | "--no-optional-locks"
                | "--no-lazy-fetch" | "--no-advice" | "--html-path" | "--man-path" | "--info-path" | "--version" | "--help" => {
                    i += 1;
                }
                _ if t.starts_with('-') => return self.refuse(what, format!("the git option {t} is not known to the guard")),
                _ => break t,
            }
        };
        let args: Vec<Arg> = rest[i + 1..].to_vec();
        if GIT_READ_ONLY.contains(&sub.as_str()) {
            return;
        }
        let deleting = matches!(
            sub.as_str(),
            "clean" | "reset" | "checkout" | "switch" | "restore" | "branch" | "tag" | "update-ref"
                | "reflog" | "gc" | "prune" | "push" | "worktree" | "rm"
        ) || (sub == "stash" && matches!(lits.get(i + 1), Some(Ok(w)) if w == "drop" || w == "clear"))
            || !GIT_BUILTINS.contains(&sub.as_str());
        if deleting {
            if let Some(c) = config_changed.clone() {
                return self.refuse(what, format!("`{c}` changes which repository or settings git uses; run the git command without it"));
            }
            if let Some(p) = self.git_env_problem() {
                return self.refuse(what, format!("{p}; the guard cannot tell which repository git uses"));
            }
        }
        let gwhat = what;
        match sub.as_str() {
            "clean" => self.git_clean(&args, &cwd, gwhat),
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
                        Err(why) => return self.refuse(what, format!("a git reset argument is not literal ({why})")),
                    }
                }
                if hard {
                    self.op(Op::GitResetHard { cwd, target: target.unwrap_or_else(|| "HEAD".into()) }, what);
                } else if let Some(t) = target {
                    // `reset --soft|--mixed|--keep|--merge <commit>` moves the
                    // branch like `git branch -f` (R2-M3). A first operand
                    // that is not a commit is a path (unstaging).
                    let spec = format!("{t}^{{commit}}");
                    match gitro::run_optional(&cwd, &["rev-parse", "--verify", "--quiet", "--end-of-options", &spec]) {
                        Ok(Some(_)) => self.op(
                            Op::GitRefs { cwd: cwd.clone(), changes: vec![RefChange::Set { refname: "HEAD".into(), shown: "HEAD".into(), to: t }] },
                            what,
                        ),
                        Ok(None) => {}
                        // Outside a repository git reset fails and changes
                        // nothing.
                        Err(_) if gitro::run(&cwd, &["rev-parse", "--git-dir"]).is_err() => {}
                        Err(e) => return self.refuse(what, format!("cannot tell whether {t} is a commit ({e})")),
                    }
                }
                self.writer_step(what);
            }
            "checkout" | "switch" | "restore" => self.git_checkout(&sub, &args, &cwd, what),
            "branch" => self.git_branch(&args, &cwd, what),
            "tag" => {
                let l = self.lits(&args);
                let words_: Vec<String> = match l.into_iter().collect() {
                    Ok(w) => w,
                    Err(why) => return self.refuse(what, format!("a git tag argument is not literal ({why})")),
                };
                let flags: Vec<&String> = words_.iter().filter(|w| w.starts_with('-')).collect();
                let names: Vec<&String> = words_.iter().filter(|w| !w.starts_with('-')).collect();
                let has = |c: char, long: &str| flags.iter().any(|f| *f == long || (!f.starts_with("--") && f.contains(c)));
                if has('d', "--delete") {
                    let changes = names.iter().map(|n| RefChange::Delete { refname: format!("refs/tags/{n}"), shown: format!("tag {n}") }).collect();
                    self.op(Op::GitRefs { cwd, changes }, what);
                } else if has('f', "--force") && !names.is_empty() {
                    let to = names.get(1).map(|s| s.to_string()).unwrap_or_else(|| "HEAD".into());
                    self.op(Op::GitRefs { cwd, changes: vec![RefChange::Set { refname: format!("refs/tags/{}", names[0]), shown: format!("tag {}", names[0]), to }] }, what);
                }
            }
            "update-ref" => {
                let words_: Vec<String> = match self.lits(&args).into_iter().collect() {
                    Ok(w) => w,
                    Err(why) => return self.refuse(what, format!("a git update-ref argument is not literal ({why})")),
                };
                if words_.iter().any(|w| w == "--stdin") {
                    return self.op(Op::Unlisted { what: what.trim().into(), why: "git update-ref --stdin reads ref changes from its input".into() }, what);
                }
                let delete = words_.iter().any(|w| w == "-d");
                let pos: Vec<&String> = words_.iter().filter(|w| !w.starts_with('-')).collect();
                let Some(r) = pos.first() else { return };
                let change = if delete {
                    RefChange::Delete { refname: r.to_string(), shown: format!("ref {r}") }
                } else {
                    let Some(to) = pos.get(1) else { return };
                    RefChange::Set { refname: r.to_string(), shown: format!("ref {r}"), to: to.to_string() }
                };
                self.op(Op::GitRefs { cwd, changes: vec![change] }, what);
            }
            "reflog" => {
                let first = args.first().and_then(|a| self.lit(a).ok()).unwrap_or_default();
                if matches!(first.as_str(), "expire" | "delete" | "drop") {
                    self.op(Op::Unlisted { what: what.trim().into(), why: "reflog entries are deleted; the guard does not list them".into() }, what);
                }
            }
            "gc" | "prune" => {
                let words_: Vec<String> = self.lits(&args).into_iter().flatten().collect();
                let dry = words_.iter().any(|w| w == "-n" || w == "--dry-run");
                // Any `--prune=<date>` other than git's default deletes
                // objects the default keeps (`--prune=1.second.ago` is
                // `--prune=now`, R2-M3).
                let prunes_now = sub == "prune" || words_.iter().any(|w| (w.starts_with("--prune=") && w != "--prune=2.weeks.ago") || w == "--prune");
                if prunes_now && !dry {
                    self.op(Op::Unlisted { what: what.trim().into(), why: "unreachable git objects are deleted; the guard does not list them".into() }, what);
                }
                self.writer_step(what);
            }
            "worktree" => {
                let words_: Vec<String> = match self.lits(&args).into_iter().collect() {
                    Ok(w) => w,
                    Err(why) => return self.refuse(what, format!("a git worktree argument is not literal ({why})")),
                };
                if words_.first().map(String::as_str) == Some("remove") {
                    let paths: Vec<Arg> = words_[1..].iter().filter(|w| !w.starts_with('-')).map(|w| Arg::word(&shell_quote(w))).collect();
                    let mut p = paths;
                    let s = Scope { cwd: Some(cwd.clone()) };
                    if let Some(targets) = self.targets(&mut p, &s, what) {
                        self.op(Op::Rm { targets, recursive: true, empty_dirs: false }, what);
                    }
                } else if words_.first().map(String::as_str) != Some("list") {
                    self.writer_step(what);
                }
            }
            "push" => self.git_push(&args, &cwd, what),
            "rm" => self.git_rm(&args, &cwd, what),
            "stash" => self.git_stash(&args, &cwd, what),
            "filter-branch" | "filter-repo" => self.op(
                Op::Unlisted { what: what.trim().into(), why: format!("git {sub} rewrites history and can delete commits and files; the guard does not list them") },
                what,
            ),
            "read-tree" | "checkout-index" | "submodule" | "merge" | "rebase" | "am" | "cherry-pick" | "revert" => {
                let words_: Vec<String> = self.lits(&args).into_iter().flatten().collect();
                let has = |long: &str, short: char| words_.iter().any(|w| w == long || (short != ' ' && w.starts_with('-') && !w.starts_with("--") && w.contains(short)));
                let loses = match sub.as_str() {
                    // `read-tree -u` updates the work tree from the index.
                    "read-tree" => has("-u", 'u') && (has("--reset", ' ') || has("-m", 'm')),
                    "checkout-index" => has("--force", 'f'),
                    "submodule" => words_.first().is_some_and(|w| w == "deinit") && has("--force", 'f'),
                    _ => has("--abort", ' '),
                };
                if loses {
                    self.op(
                        Op::Unlisted { what: what.trim().into(), why: format!("git {sub} with these options discards local changes or history; the guard does not list them") },
                        what,
                    );
                }
                self.writer_step(what);
            }
            s if !GIT_BUILTINS.contains(&s) => {
                // An alias, or an external git-<name> program.
                if alias_depth > 4 {
                    return self.refuse(what, "git aliases nest too deeply");
                }
                match gitro::run_optional(&cwd, &["config", "--get", &format!("alias.{s}")]) {
                    Ok(Some(v)) => {
                        let text = gitro::text(&v);
                        let tail: Vec<String> = args.iter().map(|a| a.raw.clone()).collect();
                        if let Some(code) = text.strip_prefix('!') {
                            // Runs as shell code at the top of the work tree.
                            let top = gitro::run(&cwd, &["rev-parse", "--show-toplevel"]).ok().map(|t| PathBuf::from(gitro::text(&t)));
                            let mut s = Scope { cwd: top };
                            let full = format!("{code} {}", tail.join(" "));
                            self.nested_in(&full, &mut s, what);
                        } else {
                            let mut words_: Vec<Arg> = match shell_split(&text) {
                                Some(w) => w.iter().map(|x| Arg::word(&shell_quote(x))).collect(),
                                None => return self.refuse(what, format!("the git alias {s} cannot be read")),
                            };
                            words_.extend(args.iter().cloned());
                            let s2 = Scope { cwd: Some(cwd.clone()) };
                            self.git_depth(&words_, &s2, what, alias_depth + 1);
                        }
                    }
                    Ok(None) => self.writer_step(what),
                    Err(e) => self.refuse(what, format!("the git alias {s} cannot be looked up ({e})")),
                }
            }
            _ => self.writer_step(what),
        }
    }

    fn git_clean(&mut self, args: &[Arg], cwd: &Path, what: &str) {
        let s = Scope { cwd: Some(cwd.to_path_buf()) };
        let Some(a) = self.expand_all(args, &s, what) else { return };
        let mut k = 0;
        let mut ended = false;
        while k < a.len() {
            let t = &a[k];
            k += 1;
            if ended || !t.starts_with('-') || t == "-" {
                continue;
            }
            match t.as_str() {
                "--" => ended = true,
                "-n" | "--dry-run" => return, // the command is its own dry run
                "-i" | "--interactive" => return self.refuse(what, "git clean -i asks on the terminal; use git clean with paths"),
                "-f" | "--force" | "-q" | "--quiet" | "-d" | "-x" | "-X" | "--no-quiet" => {}
                "-e" | "--exclude" => k += 1,
                _ if t.starts_with("--exclude=") => {}
                _ if t.starts_with("--") => return self.refuse(what, format!("the git clean option {t} is not known to the guard")),
                _ => {
                    // A short cluster, read like git: `e` takes the rest of
                    // the cluster or the next word as its value.
                    let cs: Vec<char> = t[1..].chars().collect();
                    for (j, c) in cs.iter().enumerate() {
                        match c {
                            'n' => return,
                            'i' => return self.refuse(what, "git clean -i asks on the terminal"),
                            'f' | 'q' | 'd' | 'x' | 'X' => {}
                            'e' => {
                                if j + 1 == cs.len() {
                                    k += 1;
                                }
                                break;
                            }
                            o => return self.refuse(what, format!("the git clean option -{o} is not known to the guard")),
                        }
                    }
                }
            }
        }
        self.op(Op::GitClean { cwd: cwd.to_path_buf(), args: a }, what);
    }

    fn git_checkout(&mut self, sub: &str, args: &[Arg], cwd: &Path, what: &str) {
        let words_: Vec<String> = match self.lits(args).into_iter().collect() {
            Ok(w) => w,
            Err(why) => return self.refuse(what, format!("a git {sub} argument is not literal ({why})")),
        };
        let dd = words_.iter().position(|w| w == "--");
        let before: Vec<&String> = words_[..dd.unwrap_or(words_.len())].iter().collect();
        let after: Vec<String> = dd.map(|d| words_[d + 1..].to_vec()).unwrap_or_default();
        let flag = |c: char, longs: &[&str]| before.iter().any(|f| longs.contains(&f.as_str()) || (f.starts_with('-') && !f.starts_with("--") && f.contains(c)));
        let mut positional: Vec<String> = Vec::new();
        let mut k = 0;
        while k < before.len() {
            let w = before[k];
            if matches!(w.as_str(), "-b" | "-B" | "-c" | "-C" | "--orphan" | "-s" | "--source" | "--conflict" | "--pathspec-from-file") {
                if w == "--pathspec-from-file" {
                    return self.op(Op::Unlisted { what: what.trim().into(), why: "the paths come from a file".into() }, what);
                }
                if (w == "-B" && sub == "checkout") || (w == "-C" && sub == "switch") {
                    if let Some(name) = before.get(k + 1) {
                        let to = before.get(k + 2).filter(|x| !x.starts_with('-')).map(|s| s.to_string()).unwrap_or_else(|| "HEAD".into());
                        self.op(Op::GitRefs { cwd: cwd.to_path_buf(), changes: vec![RefChange::Set { refname: format!("refs/heads/{name}"), shown: format!("branch {name}"), to }] }, what);
                    }
                }
                k += 2;
                continue;
            }
            if !w.starts_with('-') {
                positional.push(w.clone());
            }
            k += 1;
        }
        let source_opt = before.iter().position(|w| *w == "-s" || *w == "--source").and_then(|p| before.get(p + 1)).map(|s| s.to_string())
            .or_else(|| before.iter().find_map(|w| w.strip_prefix("--source=").map(String::from)));
        let force = flag('f', &["--force", "--discard-changes"]);
        let op = match sub {
            "restore" => {
                let staged = flag('S', &["--staged"]);
                let worktree = flag('W', &["--worktree"]) || !staged;
                let mut paths = positional.clone();
                paths.extend(after.clone());
                if !worktree || paths.is_empty() {
                    None
                } else {
                    Some(Op::GitDiscard { cwd: cwd.to_path_buf(), source: source_opt, paths: Some(paths), switch_to: None, staged })
                }
            }
            "switch" => force.then(|| Op::GitDiscard { cwd: cwd.to_path_buf(), source: None, paths: None, switch_to: positional.first().cloned(), staged: true }),
            _ => {
                if dd.is_some() {
                    let source = positional.first().cloned();
                    (!after.is_empty()).then(|| Op::GitDiscard { cwd: cwd.to_path_buf(), staged: source.is_some(), source, paths: Some(after.clone()), switch_to: None })
                } else if positional.is_empty() {
                    force.then(|| Op::GitDiscard { cwd: cwd.to_path_buf(), source: None, paths: None, switch_to: None, staged: true })
                } else {
                    // `git checkout X …`: a commit switches branches (with -f
                    // local changes are lost); anything else is paths.
                    let first = &positional[0];
                    let is_commit = gitro::run_optional(cwd, &["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{first}^{{commit}}")]).ok().flatten().is_some();
                    if is_commit && positional.len() == 1 {
                        force.then(|| Op::GitDiscard { cwd: cwd.to_path_buf(), source: None, paths: None, switch_to: Some(first.clone()), staged: true })
                    } else if is_commit {
                        Some(Op::GitDiscard { cwd: cwd.to_path_buf(), source: Some(first.clone()), paths: Some(positional[1..].to_vec()), switch_to: None, staged: true })
                    } else {
                        Some(Op::GitDiscard { cwd: cwd.to_path_buf(), source: None, paths: Some(positional.clone()), switch_to: None, staged: false })
                    }
                }
            }
        };
        if let Some(op) = op {
            self.op(op, what);
        }
        self.writer_step(what);
    }

    fn git_branch(&mut self, args: &[Arg], cwd: &Path, what: &str) {
        let words_: Vec<String> = match self.lits(args).into_iter().collect() {
            Ok(w) => w,
            Err(why) => return self.refuse(what, format!("a git branch argument is not literal ({why})")),
        };
        let (mut big_d, mut delete, mut force, mut remote) = (false, false, false, false);
        let (mut big_m, mut big_c) = (false, false);
        let mut names = Vec::new();
        let mut k = 0;
        while k < words_.len() {
            let t = &words_[k];
            k += 1;
            match t.as_str() {
                "--delete" => delete = true,
                "--force" => force = true,
                "--remotes" => remote = true,
                "--move" | "--copy" => {}
                "-u" | "--set-upstream-to" | "--contains" | "--no-contains" | "--merged" | "--no-merged" | "--points-at" | "--sort" | "--format" | "--color" => {
                    if !t.contains('=') && k < words_.len() && t != "--color" {
                        k += 1;
                    }
                }
                _ if t.starts_with("--") => {}
                _ if t.starts_with('-') => {
                    big_d |= t.contains('D');
                    delete |= t.contains('d');
                    force |= t.contains('f');
                    remote |= t.contains('r');
                    big_m |= t.contains('M');
                    big_c |= t.contains('C');
                }
                _ => names.push(t.clone()),
            }
        }
        let head = |n: &str| RefChange::Set { refname: format!("refs/heads/{n}"), shown: format!("branch {n}"), to: String::new() };
        let mut changes = Vec::new();
        if big_d || (delete && force) {
            for n in &names {
                changes.push(if remote {
                    RefChange::Delete { refname: format!("refs/remotes/{n}"), shown: format!("remote branch {n}") }
                } else {
                    RefChange::Delete { refname: format!("refs/heads/{n}"), shown: format!("branch {n}") }
                });
            }
        } else if big_m || big_c || ((words_.iter().any(|w| w == "--move" || w == "--copy" || w == "-m" || w == "-c")) && force) {
            // `-M old new` / `-C old new` overwrite `new`; `-M new` renames
            // the current branch.
            let (from, to) = match names.as_slice() {
                [new] => ("HEAD".to_string(), new.clone()),
                [old, new, ..] => (old.clone(), new.clone()),
                [] => return,
            };
            if let RefChange::Set { refname, shown, .. } = head(&to) {
                changes.push(RefChange::Set { refname, shown, to: from });
            }
        } else if force && !delete && !names.is_empty() {
            let to = names.get(1).cloned().unwrap_or_else(|| "HEAD".into());
            if let RefChange::Set { refname, shown, .. } = head(&names[0]) {
                changes.push(RefChange::Set { refname, shown, to });
            }
        }
        if !changes.is_empty() {
            self.op(Op::GitRefs { cwd: cwd.to_path_buf(), changes }, what);
        }
    }

    fn git_push(&mut self, args: &[Arg], cwd: &Path, what: &str) {
        let mut flags = Vec::new();
        let mut positional = Vec::new();
        let mut k = 0;
        while k < args.len() {
            let t = match self.lit(&args[k]) {
                Ok(t) => t,
                Err(why) => return self.refuse(what, format!("a git push argument is not literal ({why})")),
            };
            if matches!(t.as_str(), "-o" | "--push-option" | "--repo" | "--receive-pack" | "--exec") {
                k += 2;
                continue;
            }
            let destructive = t == "--force"
                || t.starts_with("--force-with-lease")
                || t == "--force-if-includes"
                || t == "--delete"
                || t == "--mirror"
                || t == "--prune"
                || (t.starts_with('-') && !t.starts_with("--") && (t.contains('f') || t.contains('d')));
            if destructive {
                flags.push(t.clone());
            } else if !t.starts_with('-') {
                positional.push(t.clone());
            }
            k += 1;
        }
        let refspecs: Vec<String> = positional.iter().skip(1).cloned().collect();
        let forced_ref = refspecs.iter().any(|r| r.starts_with('+') || r.starts_with(':'));
        if !flags.is_empty() || forced_ref {
            let remote = positional.first().cloned().unwrap_or_else(|| "(the default remote)".into());
            let line = format!("git push {} {} ({})", remote, refspecs.join(" "), flags.join(" ")).replace("  ", " ");
            let _ = cwd;
            self.op(Op::External { line, why: "the target is a remote repository".into() }, what);
        }
    }

    // ---- docker and other services -------------------------------------------

    fn docker(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        let mut w: Vec<String> = Vec::new();
        for l in self.lits(rest) {
            match l {
                Ok(t) => w.push(t),
                Err(why) => {
                    if w.iter().any(|x| !x.starts_with('-')) {
                        w.push("\u{0}".into()); // a non-literal argument after the subcommand
                        continue;
                    }
                    return self.refuse(what, format!("a docker argument is not literal ({why})"));
                }
            }
        }
        let mut other_daemon: Option<String> = self.docker_env.clone().or_else(|| self.cmd_env.iter().find(|n| n.starts_with("DOCKER_")).cloned());
        let mut i = 0;
        while i < w.len() && w[i].starts_with('-') {
            let t = &w[i];
            let takes = matches!(t.as_str(), "-c" | "--context" | "-H" | "--host" | "--config" | "-l" | "--log-level" | "--tlscacert" | "--tlscert" | "--tlskey");
            if matches!(t.as_str(), "-c" | "--context" | "-H" | "--host" | "--config") || t.starts_with("--context=") || t.starts_with("--host=") || t.starts_with("--config=") || t.starts_with("--tls") {
                other_daemon = Some(t.clone());
            }
            i += if takes { 2 } else { 1 };
        }
        let ws = &w[i.min(w.len())..];
        let (group, action, tail): (&str, &str, &[String]) = match ws {
            [a, tail @ ..] if a == "rm" => ("container", "rm", tail),
            [a, tail @ ..] if a == "rmi" => ("image", "rm", tail),
            [a, tail @ ..] if a == "exec" || a == "run" => ("container", a.as_str(), tail),
            [a, tail @ ..] if a == "compose" => return self.compose(&tail.iter().map(|t| Arg::word(&shell_quote(t))).collect::<Vec<_>>(), what),
            [g, a, tail @ ..] if matches!(g.as_str(), "container" | "image" | "volume" | "network" | "system" | "builder" | "buildx" | "machine") => (g.as_str(), a.as_str(), tail),
            [a, ..] if matches!(a.as_str(), "ps" | "images" | "inspect" | "logs" | "version" | "info" | "stats" | "top" | "port" | "history" | "search" | "events" | "diff") => return,
            _ => return self.writer_step(what),
        };
        if tail.iter().any(|t| t == "\u{0}") && !matches!(action, "exec" | "run") {
            return self.refuse(what, "a docker argument is not literal");
        }
        if matches!(action, "exec" | "run") {
            // The command runs inside a container: its files are outside
            // every folder.
            for start in 0..tail.len() {
                let code: Vec<String> = tail[start..].iter().map(|t| if t == "\u{0}" { "\"$X\"".into() } else { shell_quote(t) }).collect();
                if self.probe_code(&code.join(" ")) {
                    return self.op(Op::External { line: what.trim().into(), why: "the command deletes inside a container".into() }, what);
                }
            }
            return;
        }
        let names = |tail: &[String]| -> Vec<String> { tail.iter().filter(|t| !t.starts_with('-')).cloned().collect() };
        let kind = match (group, action) {
            ("container", "rm" | "remove") => DockerKind::Containers {
                names: names(tail),
                volumes: tail.iter().any(|t| t == "--volumes" || (t.starts_with('-') && !t.starts_with("--") && t.contains('v'))),
            },
            ("image", "rm" | "remove") => DockerKind::Images { names: names(tail) },
            ("volume", "rm" | "remove") => DockerKind::Volumes { names: names(tail) },
            ("network", "rm" | "remove") => DockerKind::Networks { names: names(tail) },
            (g, "prune") => DockerKind::Prune { what: g.to_string(), args: tail.to_vec() },
            // `podman system reset` removes every container, image and
            // volume; `podman machine rm|reset` removes virtual machines
            // with their disks (R2-M5).
            ("system", "reset") | ("machine", "rm" | "remove" | "reset") => {
                return self.op(
                    Op::Unlisted { what: what.trim().into(), why: format!("{group} {action} removes containers, images, volumes or machines the guard does not list") },
                    what,
                )
            }
            _ => return self.writer_step(what),
        };
        let _ = scope;
        if let Some(d) = other_daemon {
            return self.op(Op::Unlisted { what: what.trim().into(), why: format!("`{d}` picks a docker daemon the guard does not read") }, what);
        }
        self.op(Op::Docker { kind }, what);
    }

    fn compose(&mut self, rest: &[Arg], what: &str) {
        let w: Vec<String> = self.lits(rest).into_iter().map(|l| l.unwrap_or_else(|_| "\u{0}".into())).collect();
        let sub_at = {
            let mut i = 0;
            while i < w.len() && w[i].starts_with('-') {
                let takes = matches!(w[i].as_str(), "-f" | "--file" | "-p" | "--project-name" | "--profile" | "--env-file" | "--project-directory" | "--ansi" | "--parallel" | "--progress");
                i += if takes { 2 } else { 1 };
            }
            i
        };
        let Some(sub) = w.get(sub_at) else { return };
        let tail = &w[sub_at + 1..];
        match sub.as_str() {
            "down" => {
                if tail.iter().any(|t| t == "-v" || t == "--volumes" || t.starts_with("--rmi")) {
                    self.op(Op::External { line: what.trim().into(), why: "docker compose down removes the project's volumes or images".into() }, what);
                }
            }
            "rm" => self.op(Op::External { line: what.trim().into(), why: "docker compose rm removes the project's containers".into() }, what),
            "exec" | "run" => {
                for start in 0..tail.len() {
                    let code: Vec<String> = tail[start..].iter().map(|t| shell_quote(t)).collect();
                    if self.probe_code(&code.join(" ")) {
                        return self.op(Op::External { line: what.trim().into(), why: "the command deletes inside a container".into() }, what);
                    }
                }
            }
            _ => {}
        }
    }

    fn kubectl(&mut self, rest: &[Arg], what: &str) {
        let w: Vec<String> = self.lits(rest).into_iter().map(|l| l.unwrap_or_else(|_| "\u{0}".into())).collect();
        if w.iter().any(|t| t == "delete" || t == "drain") {
            return self.op(Op::External { line: what.trim().into(), why: "objects in a cluster".into() }, what);
        }
        if let Some(dd) = w.iter().position(|t| t == "--") {
            let code: Vec<String> = w[dd + 1..].iter().map(|t| shell_quote(t)).collect();
            if self.probe_code(&code.join(" ")) {
                self.op(Op::External { line: what.trim().into(), why: "the command deletes inside a container".into() }, what);
            }
        }
    }

    fn ssh(&mut self, rest: &[Arg], what: &str) {
        let valued = ["-b", "-c", "-D", "-E", "-e", "-F", "-I", "-i", "-J", "-L", "-l", "-m", "-O", "-o", "-p", "-Q", "-R", "-S", "-W", "-w", "-B", "-P"];
        let lits = self.lits(rest);
        let mut i = 0;
        while let Some(Ok(a)) = lits.get(i) {
            if valued.contains(&a.as_str()) {
                i += 2;
            } else if a.starts_with('-') && a.len() > 1 {
                i += 1;
            } else {
                break;
            }
        }
        let remote = &lits[(i + 1).min(lits.len())..];
        if remote.is_empty() {
            return;
        }
        let words_: Result<Vec<String>, String> = remote.iter().cloned().collect();
        let deletes = match words_ {
            Ok(w) => self.probe_code(&w.join(" ")),
            Err(_) => true,
        };
        if deletes {
            self.op(Op::External { line: what.trim().into(), why: "the command deletes on another machine".into() }, what);
        }
    }

    fn rsync(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        let lits: Vec<Option<String>> = rest.iter().map(|a| self.lit(a).ok()).collect();
        let deletes = lits.iter().flatten().any(|t| t.starts_with("--del") || t.starts_with("--remove-s"));
        if !deletes {
            return self.writer_step(what);
        }
        let Some(args) = self.expand_all(rest, scope, what) else { return };
        let cwd = scope.cwd.clone().expect("expand_all checked the folder");
        let short_ok = "avqhPzctpogDlHAXEuiWrnx";
        let long_ok = [
            "--delete", "--delete-before", "--delete-during", "--delete-delay", "--delete-after", "--del",
            "--progress", "--partial", "--stats", "--compress", "--checksum", "--archive", "--recursive",
            "--verbose", "--quiet", "--human-readable", "--times", "--perms", "--owner", "--group",
            "--devices", "--specials", "--links", "--hard-links", "--acls", "--xattrs", "--update",
            "--itemize-changes", "--whole-file", "--inplace", "--append", "--dry-run", "--force",
            "--mkpath", "--executability", "--omit-dir-times", "--no-motd",
        ];
        let mut positional = Vec::new();
        let (mut recursive, mut links, mut dry, mut remote_shell) = (false, false, false, false);
        let mut unread: Option<String> = None;
        let mut k = 0;
        while k < args.len() {
            let t = &args[k];
            k += 1;
            if t == "-e" || t == "--rsh" {
                remote_shell = true;
                k += 1;
                continue;
            }
            if t.starts_with("--rsh=") {
                remote_shell = true;
                continue;
            }
            if let Some(long) = t.strip_prefix("--") {
                let name = long.split('=').next().unwrap_or("");
                let full = format!("--{name}");
                if long_ok.contains(&full.as_str()) || ["--info", "--bwlimit", "--timeout", "--log-file", "--contimeout"].contains(&full.as_str()) {
                    recursive |= name == "recursive" || name == "archive";
                    links |= name == "links" || name == "archive";
                    dry |= name == "dry-run";
                } else if unread.is_none() {
                    unread = Some(t.clone());
                }
                continue;
            }
            if t.starts_with('-') && t.len() > 1 {
                for c in t[1..].chars() {
                    if !short_ok.contains(c) && unread.is_none() {
                        unread = Some(format!("-{c}"));
                    }
                    recursive |= c == 'r' || c == 'a';
                    links |= c == 'l' || c == 'a';
                    dry |= c == 'n';
                }
                continue;
            }
            positional.push(t.clone());
        }
        if dry {
            return;
        }
        let remote = remote_shell
            || positional.iter().any(|p| {
                p.starts_with("rsync://")
                    || p.split_once(':').is_some_and(|(host, _)| !host.is_empty() && !host.contains('/'))
            });
        if remote {
            return self.op(Op::External { line: what.trim().into(), why: "an end of the transfer is on another machine".into() }, what);
        }
        if args.iter().any(|t| t.starts_with("--remove-s")) {
            return self.op(Op::Unlisted { what: what.trim().into(), why: "--remove-source-files deletes the sent files".into() }, what);
        }
        if let Some(u) = unread {
            return self.op(Op::Unlisted { what: what.trim().into(), why: format!("the guard does not read the rsync option {u}") }, what);
        }
        if !recursive {
            return self.op(Op::Unlisted { what: what.trim().into(), why: "--delete without -r or -a".into() }, what);
        }
        if positional.len() < 2 {
            return;
        }
        let dest = positional.pop().unwrap_or_default();
        self.op(Op::Rsync { cwd, sources: positional, dest, links }, what);
        self.writer_step(what);
    }

    fn sqlite(&mut self, rest: &[Arg], scope: &Scope, stdin: Stdin, what: &str) {
        let Some(cwd) = scope.cwd.clone() else {
            return self.no_cwd(what);
        };
        let mut inputs: Vec<String> = Vec::new();
        let mut positional = Vec::new();
        let mut k = 0;
        while k < rest.len() {
            let t = match self.lit(&rest[k]) {
                Ok(t) => t,
                Err(why) => return self.refuse(what, format!("a sqlite3 argument is not literal ({why}); put the SQL in the command or in a quoted heredoc")),
            };
            if t.starts_with('-') && positional.is_empty() {
                let opt = t.trim_start_matches('-');
                let value = |k: usize| rest.get(k).map(|a| self.lit(a));
                match opt {
                    "cmd" => {
                        match value(k + 1) {
                            Some(Ok(v)) => inputs.push(v),
                            _ => return self.refuse(what, "sqlite3 -cmd with a value that is not literal"),
                        }
                        k += 2;
                        continue;
                    }
                    "init" => {
                        match value(k + 1) {
                            Some(Ok(f)) => match fsx::read_regular_string(&fsx::opened(&cwd, &f)) {
                                Ok(s) => inputs.push(s),
                                Err(e) => return self.refuse(what, format!("sqlite3 -init {f}: {e}")),
                            },
                            _ => return self.refuse(what, "sqlite3 -init with a value that is not literal"),
                        }
                        k += 2;
                        continue;
                    }
                    "A" | "archive" | "deserialize" | "zip" | "append" => {
                        return self.refuse(what, format!("sqlite3 -{opt} is not read by the guard"))
                    }
                    "separator" | "newline" | "nullvalue" | "vfs" | "mmap" | "maxsize" | "escape" | "heap" | "nonce" => {
                        if !matches!(value(k + 1), Some(Ok(_))) {
                            return self.refuse(what, format!("sqlite3 -{opt} with a value that is not literal"));
                        }
                        k += 2;
                        continue;
                    }
                    "pagecache" | "lookaside" => {
                        k += 3;
                        continue;
                    }
                    "readonly" | "safe" | "batch" | "bail" | "echo" | "header" | "noheader" | "csv" | "json"
                    | "line" | "list" | "box" | "column" | "html" | "markdown" | "table" | "tabs" | "quote"
                    | "ascii" | "interactive" | "nofollow" | "memtrace" | "stats" | "version" | "help"
                    | "no-rowid-in-view" | "unsafe-testing" | "utf8" | "ifexists" => {}
                    _ => return self.refuse(what, format!("the sqlite3 option {t} is not known to the guard")),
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
        if db.starts_with("file:") {
            return self.refuse(what, "a file: URI as the database name; write the file path");
        }
        inputs.extend(positional[1..].iter().cloned());
        if positional.len() == 1 {
            match self.input_text(&stdin, scope) {
                Ok(Some(t)) => inputs.push(String::from_utf8_lossy(&t).into_owned()),
                Ok(None) => {}
                Err(why) => return self.refuse(what, format!("the SQL sqlite3 reads cannot be read: {why}")),
            }
        }
        let mut statements = Vec::new();
        let mut writes = false;
        for input in &inputs {
            let (dots, sqltext) = sql::split_sqlite_input(input);
            for d in &dots {
                let cmd = d.split_whitespace().next().unwrap_or("");
                // Only these read-only dot-commands, written in full (the
                // shell also accepts abbreviations, which are refused).
                if !matches!(
                    cmd,
                    ".tables" | ".schema" | ".headers" | ".mode" | ".width" | ".indexes" | ".indices"
                        | ".timer" | ".echo" | ".nullvalue" | ".separator" | ".show" | ".help"
                        | ".databases" | ".dbinfo" | ".changes" | ".bail" | ".eqp" | ".print"
                        | ".prompt" | ".stats" | ".quit" | ".exit" | ".fullschema" | ".lint"
                        | ".explain" | ".timeout" | ".dump"
                ) {
                    return self.refuse(what, format!("the sqlite3 command {cmd} is not one of the read-only dot-commands the guard accepts"));
                }
            }
            match sql::statements(&sqltext) {
                Ok(sts) => {
                    for s in sts {
                        if s.has_word("ATTACH") || s.has_word("DETACH") {
                            return self.refuse(what, "ATTACH opens another database the guard does not list; run the SQL against that database directly");
                        }
                        if !matches!(s.first_word().as_str(), "SELECT" | "PRAGMA" | "EXPLAIN" | "WITH" | "VALUES" | "BEGIN" | "COMMIT" | "END" | "ROLLBACK") {
                            writes = true;
                        }
                        // A plain INSERT can delete rows through the schema
                        // (R2-M4); the dry run reads the schema.
                        if s.deletes() || s.insert_table().is_some() {
                            statements.push(s.text.trim().to_string());
                        }
                    }
                }
                Err(e) => return self.refuse(what, format!("the SQL cannot be read ({e})")),
            }
        }
        if !statements.is_empty() {
            let db = fsx::resolve(&cwd, &db);
            self.op(Op::Sqlite { db, statements }, what);
        }
        if writes {
            self.writer_step(what);
        }
    }

    fn server_sql(&mut self, client: &str, inputs: &[String], what: &str) {
        let mut statements = Vec::new();
        for input in inputs {
            match sql::statements(input) {
                Ok(sts) => {
                    for s in sts {
                        let dynamic = s.has_word("DO") && s.first_word() == "DO"
                            || s.first_word() == "EXECUTE"
                            || s.first_word() == "CALL"
                            || s.first_word() == "COPY";
                        if s.deletes() || dynamic {
                            statements.push(s.text.trim().to_string());
                        }
                    }
                }
                Err(e) => return self.refuse(what, format!("the SQL cannot be read ({e})")),
            }
        }
        for s in statements {
            self.op(Op::External { line: format!("{client}: {s}"), why: "the rows are on a database server".into() }, what);
        }
    }

    fn psql(&mut self, rest: &[Arg], scope: &Scope, stdin: Stdin, what: &str) {
        let Some(cwd) = scope.cwd.clone() else {
            return self.no_cwd(what);
        };
        let mut inputs = Vec::new();
        let mut has_source = false;
        let mut k = 0;
        while k < rest.len() {
            let t = match self.lit(&rest[k]) {
                Ok(t) => t,
                Err(why) => return self.refuse(what, format!("a psql argument is not literal ({why})")),
            };
            let value = |k: usize| rest.get(k + 1).map(|a| self.lit(a));
            if t == "-c" || t == "--command" {
                has_source = true;
                match value(k) {
                    Some(Ok(v)) => inputs.push(v),
                    _ => return self.refuse(what, "psql -c with SQL that is not literal"),
                }
                k += 2;
                continue;
            }
            if let Some(v) = t.strip_prefix("--command=") {
                has_source = true;
                inputs.push(v.to_string());
            }
            let file = if t == "-f" || t == "--file" {
                k += 1;
                match value(k - 1) {
                    Some(Ok(v)) => Some(v),
                    _ => return self.refuse(what, "psql -f with a file name that is not literal"),
                }
            } else {
                t.strip_prefix("--file=").map(str::to_string)
            };
            if let Some(f) = file {
                has_source = true;
                if f == "-" {
                    match self.input_text(&stdin, scope) {
                        Ok(Some(s)) => inputs.push(String::from_utf8_lossy(&s).into_owned()),
                        Ok(None) => {}
                        Err(why) => return self.refuse(what, format!("the SQL psql reads cannot be read: {why}")),
                    }
                } else {
                    match fsx::read_regular_string(&fsx::opened(&cwd, &f)) {
                        Ok(s) => inputs.push(s),
                        Err(e) => return self.refuse(what, format!("psql -f {f}: {e}")),
                    }
                }
            }
            k += 1;
        }
        if !has_source {
            match self.input_text(&stdin, scope) {
                Ok(Some(s)) => inputs.push(String::from_utf8_lossy(&s).into_owned()),
                Ok(None) => {}
                Err(why) => return self.refuse(what, format!("the SQL psql reads cannot be read: {why}")),
            }
        }
        for input in &inputs {
            for line in input.lines() {
                let l = line.trim_start();
                let meta = l.split_whitespace().next().unwrap_or("");
                if matches!(meta, "\\i" | "\\ir" | "\\include" | "\\include_relative" | "\\!" | "\\o" | "\\out" | "\\w" | "\\write" | "\\copy" | "\\gexec" | "\\lo_unlink" | "\\lo_import" | "\\lo_export" | "\\setenv" | "\\cd")
                    || l.contains("\\gexec")
                    || (meta == "\\g" && l.split_whitespace().nth(1).is_some())
                {
                    return self.refuse(what, format!("the psql meta-command {meta} runs a file or shell command, writes a file, or runs SQL the guard cannot see"));
                }
            }
        }
        self.server_sql("psql", &inputs, what);
    }

    fn mysql(&mut self, rest: &[Arg], scope: &Scope, stdin: Stdin, what: &str) {
        let mut inputs = Vec::new();
        let mut has_source = false;
        let mut k = 0;
        while k < rest.len() {
            let t = match self.lit(&rest[k]) {
                Ok(t) => t,
                Err(why) => return self.refuse(what, format!("a mysql argument is not literal ({why})")),
            };
            if t == "-e" || t == "--execute" {
                has_source = true;
                match rest.get(k + 1).map(|a| self.lit(a)) {
                    Some(Ok(v)) => inputs.push(v),
                    _ => return self.refuse(what, "mysql -e with SQL that is not literal"),
                }
                k += 2;
                continue;
            }
            if let Some(v) = t.strip_prefix("--execute=").or_else(|| t.strip_prefix("-e").filter(|v| !v.is_empty())) {
                has_source = true;
                inputs.push(v.to_string());
            }
            k += 1;
        }
        if !has_source {
            match self.input_text(&stdin, scope) {
                Ok(Some(s)) => inputs.push(String::from_utf8_lossy(&s).into_owned()),
                Ok(None) => {}
                Err(why) => return self.refuse(what, format!("the SQL mysql reads cannot be read: {why}")),
            }
        }
        for i in &inputs {
            let low = i.to_ascii_lowercase();
            if low.lines().any(|l| { let l = l.trim_start(); l.starts_with("source ") || l.starts_with("\\.") || l.starts_with("system ") || l.starts_with("\\!") }) {
                return self.refuse(what, "a mysql client command runs a file or a shell command");
            }
        }
        self.server_sql("mysql", &inputs, what);
    }

    fn mongo(&mut self, rest: &[Arg], scope: &Scope, stdin: Stdin, what: &str) {
        let mut codes = Vec::new();
        let mut k = 0;
        let mut script = false;
        while k < rest.len() {
            let t = self.lit(&rest[k]).unwrap_or_default();
            if t == "--eval" {
                match rest.get(k + 1).map(|a| self.lit(a)) {
                    Some(Ok(v)) => codes.push(v),
                    _ => return self.refuse(what, "mongosh --eval with code that is not literal"),
                }
                k += 2;
                continue;
            }
            if let Some(v) = t.strip_prefix("--eval=") {
                codes.push(v.to_string());
            } else if t.ends_with(".js") {
                script = true;
            }
            k += 1;
        }
        if codes.is_empty() && !script {
            if let Ok(Some(s)) = self.input_text(&stdin, scope) {
                codes.push(String::from_utf8_lossy(&s).into_owned());
            }
        }
        let deletes = codes.iter().any(|c| {
            ["drop", "delete", "remove(", "update", "replace", "rename", "findAndModify", "findOneAnd", "bulkWrite", "runCommand", "eval"].iter().any(|w| c.contains(w))
        });
        if deletes {
            self.op(Op::External { line: what.trim().into(), why: "documents on a database server".into() }, what);
        }
    }

    fn redis(&mut self, rest: &[Arg], scope: &Scope, stdin: Stdin, what: &str) {
        const DELETING: &[&str] = &[
            "FLUSHALL", "FLUSHDB", "DEL", "UNLINK", "GETDEL", "EVAL", "EVALSHA", "FCALL", "SCRIPT",
            "FUNCTION", "SWAPDB", "RENAME", "MIGRATE", "EXPIRE", "PEXPIRE", "EXPIREAT", "RESTORE",
            "SET", "MSET", "HDEL", "SREM", "ZREM", "LREM", "XDEL", "XTRIM", "LTRIM",
        ];
        let words_: Vec<String> = self.lits(rest).into_iter().map(|l| l.unwrap_or_default().to_ascii_uppercase()).collect();
        let mut hit = words_.iter().any(|w| DELETING.contains(&w.as_str()));
        if !hit && words_.iter().all(|w| w.starts_with('-') || w.chars().all(|c| c.is_ascii_digit()) || w.contains('.')) {
            if let Ok(Some(s)) = self.input_text(&stdin, scope) {
                let t = String::from_utf8_lossy(&s).to_ascii_uppercase();
                hit = t.split_whitespace().any(|w| DELETING.contains(&w));
            }
        }
        if hit {
            self.op(Op::External { line: what.trim().into(), why: "keys on a database server".into() }, what);
        }
    }

    // ---- shells and interpreters -------------------------------------------

    fn shell(&mut self, name: &str, rest: &[Arg], scope: &Scope, stdin: Stdin, what: &str) {
        let mut has_c = false;
        let mut k = 0;
        while k < rest.len() {
            let t = match self.lit(&rest[k]) {
                Ok(t) => t,
                Err(why) => {
                    return self.refuse(what, format!("the shell code or script name is not literal ({why}), so the guard cannot read the code"));
                }
            };
            if matches!(t.as_str(), "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file") {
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
        if (name == "fish" || name == "csh" || name == "tcsh")
            && (has_c || k >= rest.len()) {
                return self.refuse(what, format!("{name} code is not read by the guard"));
            }
        if has_c {
            match rest.get(k).map(|a| self.lit(a)) {
                Some(Ok(code)) => self.nested(&code, scope, what),
                Some(Err(why)) => self.refuse(what, format!("the shell code is not literal ({why})")),
                None => {}
            }
            return;
        }
        if let Some(script) = rest.get(k) {
            let s = self.lit(script).unwrap_or_default();
            if s == "/dev/stdin" || s == "-" {
                // falls through to the input below
            } else if s.starts_with("/dev/") {
                return self.refuse(what, format!("the shell runs code from {s}, which the guard cannot read"));
            } else {
                return self.writer_step(what); // a script file (§1.6: not read)
            }
        }
        match self.input_text(&stdin, scope) {
            Ok(Some(code)) => self.nested(&String::from_utf8_lossy(&code), scope, what),
            Ok(None) => {}
            Err(why) => self.refuse(what, format!("the shell code on its input cannot be read exactly: {why}")),
        }
    }

    // ----- overwrites (ADR-041 §1.2, operator decision 2026-11-11) -----

    /// Keep the destinations where something exists now; the dry run checks
    /// again. A destination that does not exist is not an overwrite.
    fn overwrite(&mut self, dests: Vec<Dest>, how: &str, what: &str) {
        let dests: Vec<Dest> = dests
            .into_iter()
            .filter(|d| std::fs::symlink_metadata(&d.target.real).is_ok() || std::fs::metadata(d.target.followed()).is_ok())
            .collect();
        if !dests.is_empty() {
            self.op(Op::Overwrite { dests, how: how.to_string() }, what);
        }
    }

    /// One literal option value as an operand word.
    fn value_arg(&self, rest: &[Arg], i: &mut usize, attached: &str) -> Option<Arg> {
        if attached.is_empty() {
            *i += 1;
            rest.get(*i).cloned()
        } else {
            Some(Arg::word(&shell_quote(attached)))
        }
    }

    /// `mv`, `cp` and `install` (GNU and BSD options): every source's final
    /// destination (`-t DIR`, `-T`, a last operand that is a folder, `cp
    /// --parents`) that exists is overwritten. `-n`, `--update=none`,
    /// `mv --exchange` and `install -d` overwrite nothing.
    fn copy_move(&mut self, prog: &str, gnu: bool, rest: &[Arg], scope: &Scope, what: &str) {
        let mut operands: Vec<Arg> = Vec::new();
        let mut target_dir: Option<Arg> = None;
        let (mut no_target_dir, mut no_clobber, mut recursive, mut follow_all, mut follow_cmd) = (false, false, false, false, false);
        let (mut no_deref, mut replace, mut parents, mut nothing_lost) = (false, false, false, false);
        let (flags, valued): (&str, &str) = match prog {
            "mv" => ("bfinuvTZh", "tS"),
            "cp" => ("abdfHilLnPpRrsTuvxZcX", "tS"),
            _ if gnu => ("bcCdDpsvTZ", "gmoSt"),
            _ => ("bCcdDMpsSUvT", "Bfgmot"),
        };
        let mut i = 0;
        let mut ended = false;
        while i < rest.len() {
            let a = &rest[i];
            let t = match self.lit(a) {
                Ok(t) if !ended => t,
                _ => {
                    operands.push(a.clone());
                    i += 1;
                    continue;
                }
            };
            if t == "--" {
                ended = true;
            } else if let Some(long) = t.strip_prefix("--") {
                let (k, v) = match long.split_once('=') {
                    Some((k, v)) => (k, Some(v)),
                    None => (long, None),
                };
                match (prog, k) {
                    (_, "target-directory") => {
                        target_dir = self.value_arg(rest, &mut i, v.unwrap_or(""));
                        if target_dir.is_none() {
                            return self.refuse(what, format!("{prog} --target-directory without a folder"));
                        }
                    }
                    (_, "no-target-directory") => no_target_dir = true,
                    (_, "suffix") | ("install", "mode" | "owner" | "group" | "strip-program") => {
                        if v.is_none() {
                            i += 1;
                        }
                    }
                    ("mv" | "cp", "no-clobber") => no_clobber = true,
                    ("mv" | "cp", "update") => no_clobber |= matches!(v, Some("none" | "none-fail")),
                    ("mv", "exchange") => nothing_lost = true,
                    ("cp", "archive") => {
                        recursive = true;
                        no_deref = true;
                    }
                    ("cp", "recursive") => recursive = true,
                    ("cp", "dereference") => follow_all = true,
                    ("cp", "no-dereference") => no_deref = true,
                    ("cp", "remove-destination" | "link" | "symbolic-link") => replace = true,
                    ("cp", "parents") => parents = true,
                    ("install", "directory") => nothing_lost = true,
                    (_, "force" | "interactive" | "verbose" | "backup" | "strip-trailing-slashes" | "context" | "debug")
                    | ("mv", "no-copy")
                    | ("cp", "preserve" | "no-preserve" | "reflink" | "sparse" | "one-file-system" | "attributes-only" | "copy-contents" | "keep-directory-symlink")
                    | ("install", "compare" | "preserve-timestamps" | "strip" | "preserve-context") => {}
                    _ => return self.refuse(what, format!("the {prog} option {t} is not known to the guard")),
                }
            } else if t.len() > 1 && t.starts_with('-') {
                let cs: Vec<char> = t[1..].chars().collect();
                for (k, &c) in cs.iter().enumerate() {
                    if valued.contains(c) {
                        let attached: String = cs[k + 1..].iter().collect();
                        let v = self.value_arg(rest, &mut i, &attached);
                        if c == 't' {
                            if v.is_none() {
                                return self.refuse(what, format!("{prog} -t without a folder"));
                            }
                            target_dir = v;
                        }
                        break;
                    }
                    if !flags.contains(c) {
                        return self.refuse(what, format!("the {prog} option -{c} is not known to the guard"));
                    }
                    match (prog, c) {
                        (_, 'T') => no_target_dir = true,
                        ("mv" | "cp", 'n') => no_clobber = true,
                        ("cp", 'a') => {
                            recursive = true;
                            no_deref = true;
                        }
                        ("cp", 'r' | 'R') => recursive = true,
                        ("cp", 'L') => follow_all = true,
                        ("cp", 'H') => follow_cmd = true,
                        ("cp", 'P' | 'd') => no_deref = true,
                        ("cp", 'l' | 's') => replace = true,
                        ("install", 'd') => nothing_lost = true,
                        _ => {}
                    }
                }
            } else {
                operands.push(a.clone());
            }
            i += 1;
        }
        if no_clobber || nothing_lost {
            return self.writer_step(what);
        }
        let Some(cwd) = scope.cwd.clone() else {
            return self.no_cwd(what);
        };
        let Some(mut all) = self.targets(&mut operands, scope, what) else { return };
        let dir = match target_dir {
            Some(a) => {
                let Some(mut t) = self.targets(&mut [a], scope, what) else { return };
                if t.len() != 1 {
                    return self.refuse(what, format!("the {prog} target folder must be one path"));
                }
                t.pop()
            }
            None => None,
        };
        let mut single = None;
        let dir = match dir {
            Some(d) => Some(d),
            None => {
                let Some(last) = all.pop() else { return self.writer_step(what) };
                if all.is_empty() {
                    return self.writer_step(what);
                }
                if no_target_dir || !std::fs::metadata(last.followed()).map(|m| m.is_dir()).unwrap_or(false) {
                    if all.len() != 1 {
                        // Several sources onto one non-folder: the program fails.
                        return self.writer_step(what);
                    }
                    single = Some(last);
                    None
                } else {
                    Some(last)
                }
            }
        };
        let mut dests = Vec::new();
        for src in &all {
            let fin = match (&dir, &single) {
                (Some(d), _) => {
                    let base = if parents {
                        src.written.trim_start_matches('/').to_string()
                    } else {
                        match src.written.trim_end_matches('/').rsplit('/').next() {
                            Some(b) if !b.is_empty() => b.to_string(),
                            _ => continue,
                        }
                    };
                    fsx::resolve(&cwd, &format!("{}/{base}", d.written.trim_end_matches('/')))
                }
                (None, Some(s)) => s.clone(),
                (None, None) => continue,
            };
            let mode = if prog == "cp" {
                let deref = !no_deref && (follow_all || follow_cmd || !recursive) || src.trailing_slash;
                let sm = if deref { std::fs::metadata(src.followed()) } else { std::fs::symlink_metadata(&src.real) };
                let Ok(sm) = sm else { continue };
                if sm.is_dir() {
                    if !recursive {
                        continue; // cp omits a folder without -r
                    }
                    Mode::Merge { source: src.followed(), follow: follow_all, replace }
                } else if replace || sm.file_type().is_symlink() {
                    Mode::Replace
                } else {
                    Mode::WriteThrough
                }
            } else {
                if std::fs::symlink_metadata(src.acted()).is_err() || src.acted() == fin.acted() {
                    continue; // a missing source, or onto itself: the program fails
                }
                Mode::Replace
            };
            dests.push(Dest { target: fin, mode });
        }
        self.overwrite(dests, prog, what);
        self.writer_step(what);
    }

    /// `dd of=FILE`: an existing regular file is overwritten (followed
    /// through a link); a block device goes to the operator. `conv=notrunc`
    /// with `oflag=append` only appends.
    fn dd(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        let (mut of, mut notrunc, mut append) = (None, false, false);
        for a in rest {
            let t = match self.lit(a) {
                Ok(t) => t,
                Err(why) => return self.refuse(what, format!("a dd operand is not literal ({why})")),
            };
            if let Some(v) = t.strip_prefix("of=") {
                of = Some(v.to_string());
            } else if let Some(v) = t.strip_prefix("conv=") {
                notrunc |= v.split(',').any(|x| x == "notrunc");
            } else if let Some(v) = t.strip_prefix("oflag=") {
                append |= v.split(',').any(|x| x == "append");
            }
        }
        if let Some(of) = of.filter(|_| !(notrunc && append)) {
            let Some(mut t) = self.targets(&mut [Arg::word(&shell_quote(&of))], scope, what) else { return };
            let t = t.remove(0);
            use std::os::unix::fs::FileTypeExt;
            match std::fs::metadata(t.followed()) {
                Ok(m) if m.file_type().is_block_device() => self.op(
                    Op::Unlisted { what: what.trim().into(), why: format!("dd writes the block device {}; every file system on it can be lost", t.followed().display()) },
                    what,
                ),
                Ok(m) if m.is_file() => self.overwrite(vec![Dest { target: t, mode: Mode::WriteThrough }], "dd", what),
                _ => {}
            }
        }
        self.writer_step(what);
    }

    /// `sponge FILE` (moreutils) rewrites the file; `-a` appends. Like
    /// `tee`, it is a writer only when it creates a file, so `sort f |
    /// sponge f` is a listed overwrite, not a writer next to it.
    fn sponge(&mut self, rest: &[Arg], scope: &Scope, what: &str) {
        let (opts, mut raws) = self.split_options(rest);
        if opts.iter().any(|o| o == "-a") {
            return self.writer_step(what);
        }
        if let Some(targets) = self.targets(&mut raws, scope, what) {
            let (existing, new): (Vec<_>, Vec<_>) = targets
                .into_iter()
                .partition(|t| std::fs::metadata(t.followed()).map(|m| m.is_file()).unwrap_or(false));
            let dests = existing.into_iter().map(|t| Dest { target: t, mode: Mode::WriteThrough }).collect();
            self.overwrite(dests, "sponge", what);
            if !new.is_empty() {
                self.writer_step(what);
            }
        }
    }

    /// The files of an in-place edit (`files` are argument indices).
    fn edit_files(&mut self, rest: &[Arg], files: &[usize], follow: bool, how: &str, scope: &Scope, what: &str) {
        let mut raws: Vec<Arg> = files.iter().filter_map(|i| rest.get(*i).cloned()).collect();
        if raws.is_empty() {
            return self.writer_step(what);
        }
        if let Some(targets) = self.targets(&mut raws, scope, what) {
            let dests = targets.into_iter().map(|t| Dest { target: t, mode: Mode::Edit { follow } }).collect();
            self.overwrite(dests, how, what);
        }
        self.writer_step(what);
    }

    /// `sed -i` / `sed --in-place` (GNU), `sed -i EXT` / `-I EXT` (BSD).
    /// Without `-e`/`-f` the first operand is the script; the rest are the
    /// edited files.
    fn sed(&mut self, gnu: bool, rest: &[Arg], scope: &Scope, what: &str) {
        let (mut inplace, mut follow, mut script_given) = (false, false, false);
        let mut unknown: Option<String> = None;
        let mut operands: Vec<usize> = Vec::new();
        let mut i = 0;
        let mut ended = false;
        while i < rest.len() {
            let t = match self.lit(&rest[i]) {
                Ok(t) if !ended => t,
                _ => {
                    operands.push(i);
                    i += 1;
                    continue;
                }
            };
            if t == "--" {
                ended = true;
            } else if let Some(long) = t.strip_prefix("--") {
                let (k, has_v) = match long.split_once('=') {
                    Some((k, _)) => (k, true),
                    None => (long, false),
                };
                match k {
                    "in-place" => inplace = true,
                    "follow-symlinks" => follow = true,
                    "expression" | "file" => {
                        script_given = true;
                        if !has_v {
                            i += 1;
                        }
                    }
                    "line-length" => {
                        if !has_v {
                            i += 1;
                        }
                    }
                    "quiet" | "silent" | "debug" | "posix" | "regexp-extended" | "separate" | "sandbox"
                    | "unbuffered" | "null-data" | "zero-terminated" | "help" | "version" => {}
                    _ => unknown = Some(t.clone()),
                }
            } else if t.len() > 1 && t.starts_with('-') {
                let cs: Vec<char> = t[1..].chars().collect();
                for (k, &c) in cs.iter().enumerate() {
                    let attached = k + 1 < cs.len();
                    match c {
                        'e' | 'f' => {
                            script_given = true;
                            if !attached {
                                i += 1;
                            }
                            break;
                        }
                        'l' => {
                            if !attached {
                                i += 1;
                            }
                            break;
                        }
                        // GNU: the rest of the cluster is the backup suffix
                        // (`-in` is `-i` with suffix `n`). BSD: the
                        // extension is required, attached or the next word.
                        'i' | 'I' if gnu && c == 'i' => {
                            inplace = true;
                            break;
                        }
                        'i' | 'I' if !gnu => {
                            inplace = true;
                            if !attached {
                                i += 1;
                            }
                            break;
                        }
                        'n' | 'r' | 'E' | 's' | 'u' | 'z' => {}
                        'a' if !gnu => {}
                        _ => unknown = Some(format!("-{c}")),
                    }
                }
            } else {
                operands.push(i);
            }
            i += 1;
        }
        if !inplace {
            return;
        }
        if let Some(u) = unknown {
            return self.refuse(what, format!("the sed option {u} is not known to the guard"));
        }
        let files: Vec<usize> = if script_given { operands } else { operands.into_iter().skip(1).collect() };
        self.edit_files(rest, &files, follow, "sed -i", scope, what);
    }

    /// `perl -i` / `ruby -i` and `gawk -i inplace`: the edited files.
    fn inplace(&mut self, lang: Lang, rest: &[Arg], scope: &Scope, what: &str) {
        let args: Vec<Option<String>> = rest.iter().map(|a| self.lit(a).ok()).collect();
        let how = match lang {
            Lang::Perl => "perl -i",
            Lang::Ruby => "ruby -i",
            _ => "gawk -i inplace",
        };
        match inline::inplace_files(lang, &args) {
            Ok(Some(files)) => self.edit_files(rest, &files, false, how, scope, what),
            Ok(None) => {}
            Err(why) => self.refuse(what, format!("the guard cannot read the {how} arguments ({why})")),
        }
    }

    /// `git rm [--cached] <pathspec>…`.
    fn git_rm(&mut self, args: &[Arg], cwd: &Path, what: &str) {
        let (mut cached, mut dry, mut ended) = (false, false, false);
        let mut specs: Vec<Arg> = Vec::new();
        for a in args {
            let t = match self.lit(a) {
                Ok(t) => t,
                Err(why) => return self.refuse(what, format!("a git rm argument is not literal ({why})")),
            };
            if ended || !t.starts_with('-') || t == "-" {
                specs.push(a.clone());
                continue;
            }
            match t.as_str() {
                "--" => ended = true,
                "--cached" => cached = true,
                "--dry-run" => dry = true,
                "--force" | "--quiet" | "--ignore-unmatch" | "--sparse" | "--pathspec-file-nul" | "-r" => {}
                _ if t.starts_with("--pathspec-from-file") => {
                    return self.op(Op::Unlisted { what: what.trim().into(), why: "the paths come from a file".into() }, what);
                }
                _ if !t.starts_with("--") => {
                    for c in t[1..].chars() {
                        match c {
                            'n' => dry = true,
                            'r' | 'f' | 'q' => {}
                            _ => return self.refuse(what, format!("the git rm option -{c} is not known to the guard")),
                        }
                    }
                }
                _ => return self.refuse(what, format!("the git rm option {t} is not known to the guard")),
            }
        }
        if dry {
            return;
        }
        let s = Scope { cwd: Some(cwd.to_path_buf()) };
        let Some(pathspecs) = self.expand_all(&specs, &s, what) else { return };
        if !pathspecs.is_empty() {
            self.op(Op::GitRm { cwd: cwd.to_path_buf(), pathspecs, cached }, what);
        }
        self.writer_step(what);
    }

    /// `git stash drop [<stash>]` and `git stash clear`.
    fn git_stash(&mut self, args: &[Arg], cwd: &Path, what: &str) {
        let words_: Vec<String> = match self.lits(args).into_iter().collect() {
            Ok(w) => w,
            Err(why) => return self.refuse(what, format!("a git stash argument is not literal ({why})")),
        };
        match words_.first().map(String::as_str) {
            Some("clear") => self.op(Op::GitStash { cwd: cwd.to_path_buf(), which: None }, what),
            Some("drop") => {
                let named: Vec<&String> = words_[1..].iter().filter(|w| !w.starts_with('-')).collect();
                let n = match named.first() {
                    None => Some(0),
                    Some(w) => {
                        let inner = w
                            .strip_prefix("refs/stash@{")
                            .or_else(|| w.strip_prefix("stash@{"))
                            .and_then(|r| r.strip_suffix('}'))
                            .unwrap_or(w);
                        inner.parse::<usize>().ok()
                    }
                };
                match n {
                    Some(n) => self.op(Op::GitStash { cwd: cwd.to_path_buf(), which: Some(n) }, what),
                    None => self.op(Op::Unlisted { what: what.trim().into(), why: "the stash entry is not named as stash@{n}".into() }, what),
                }
            }
            _ => {}
        }
        self.writer_step(what);
    }

    fn inline(&mut self, lang: Lang, rest: &[Arg], scope: &Scope, stdin: Stdin, what: &str) {
        let args: Vec<Option<String>> = rest.iter().map(|a| self.lit(a).ok()).collect();
        let codes = match inline::code_args(lang, &args) {
            Ok(Source::Code(c)) => c,
            Ok(Source::Script) => return,
            Ok(Source::Stdin) => match self.input_text(&stdin, scope) {
                Ok(Some(code)) => vec![String::from_utf8_lossy(&code).into_owned()],
                Ok(None) => return,
                Err(why) => return self.refuse(what, format!("the code on its input cannot be read: {why}")),
            },
            Err(why) => return self.refuse(what, format!("the guard cannot read the interpreter's arguments ({why})")),
        };
        for code in codes {
            if let Some(call) = inline::delete_call(lang, &code) {
                return self.refuse(
                    what,
                    format!("the inline code uses `{call}`, which can delete or overwrite files or start a program; the guard cannot list what it deletes"),
                );
            }
        }
    }
}

/// The character of GNU xargs `-d`, decoded as GNU xargs does (R2-M6): one
/// character, or a backslash escape `\a \b \f \n \r \t \v \\`, `\NNN`
/// (octal) or `\xHH` (hex). Anything else is `None` (the guard refuses).
fn delimiter(s: &str) -> Option<char> {
    let cs: Vec<char> = s.chars().collect();
    match cs.as_slice() {
        [c] => return c.is_ascii().then_some(*c),
        ['\\', c] => {
            let v = match c {
                'a' => '\u{7}',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'v' => '\u{b}',
                '\\' => '\\',
                '0'..='7' => char::from(c.to_digit(8)? as u8),
                _ => return None,
            };
            return Some(v);
        }
        _ => {}
    }
    let rest = s.strip_prefix('\\')?;
    let n = if let Some(h) = rest.strip_prefix('x').or_else(|| rest.strip_prefix('X')) {
        if h.is_empty() || h.len() > 2 {
            return None;
        }
        u32::from_str_radix(h, 16).ok()?
    } else {
        if rest.is_empty() || rest.len() > 3 {
            return None;
        }
        u32::from_str_radix(rest, 8).ok()?
    };
    // Bytes above 0x7f are not one UTF-8 character; refuse them.
    (n <= 0x7f).then(|| char::from(n as u8))
}

/// Quote a string for the shell (single quotes).
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Split a git alias value into words (quotes and backslashes).
fn shell_split(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut chars = s.chars();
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
                        Some('\\') if c == '"' => cur.push(chars.next()?),
                        Some(o) => cur.push(o),
                        None => return None,
                    }
                }
            }
            '\\' => {
                started = true;
                cur.push(chars.next()?);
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
    Some(out)
}

/// A single `rm`/`unlink`/`rmdir` with literal options and glob operands:
/// the same command with each matched path written out (finding M3).
fn glob_rewrite(program: &ast::Program, env: &Env) -> Option<GlobRewrite> {
    let [cc] = program.complete_commands.as_slice() else { return None };
    let [item] = cc.0.as_slice() else { return None };
    if !matches!(item.1, ast::SeparatorOperator::Sequence) || !item.0.additional.is_empty() {
        return None;
    }
    let [ast::Command::Simple(sc)] = item.0.first.seq.as_slice() else { return None };
    if sc.prefix.is_some() {
        return None;
    }
    let name = sc.word_or_name.as_ref()?;
    let name_lit = words::literal(&name.value, &env.home).ok()?;
    if !matches!(program_name(&name_lit).as_str(), "rm" | "unlink" | "rmdir") {
        return None;
    }
    let mut opts = Vec::new();
    let mut operands = Vec::new();
    let mut any_glob = false;
    let mut ended = false;
    for it in sc.suffix.iter().flat_map(|s| s.0.iter()) {
        let ast::CommandPrefixOrSuffixItem::Word(w) = it else { return None };
        let p = words::parse(&w.value, &env.home).ok()?;
        let t = p.text();
        if !ended && t == "--" {
            ended = true;
            continue;
        }
        if !ended && t.starts_with('-') && t.len() > 1 && !p.has_glob() {
            opts.push(t);
            continue;
        }
        any_glob |= p.has_glob();
        let ex = p.expand(&env.cwd, false).ok()?;
        operands.extend(ex);
    }
    if !any_glob {
        return None;
    }
    let mut parts = vec![shell_quote(&name_lit)];
    parts.extend(opts.iter().map(|o| shell_quote(o)));
    parts.push("--".into());
    parts.extend(operands.iter().map(|o| shell_quote(o)));
    Some(GlobRewrite { command: parts.join(" ") })
}
