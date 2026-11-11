//! Reading a Bash tool command with the bash grammar (brush-parser, the
//! parser the delete guard of ADR-041 uses), for the approval hook.
//!
//! [`analyze`] lists every simple command the text would run: in lists,
//! pipelines, subshells, groups, loops, conditionals, function bodies,
//! command substitutions and process substitutions. For each it gives the
//! arguments as the shell would pass them when they can be known before the
//! command runs (quotes, escapes, `~`), or marks them unresolved
//! (parameter expansions, command substitutions, arithmetic, unquoted
//! globs), and says where its standard input comes from. `eval` and
//! `sh|bash|zsh|dash -c` with literal code are parsed the same way, nested.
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
}

/// Everything [`analyze`] found.
#[derive(Debug, Clone, Default)]
pub struct Analysis {
    pub commands: Vec<SimpleCmd>,
    /// Code the hook cannot read: `eval` or `sh -c` with non-literal code.
    /// One line per case.
    pub opaque: Vec<String>,
}

const MAX_DEPTH: usize = 6;

/// Parse `command` and list its simple commands.
pub fn analyze(command: &str) -> Result<Analysis, String> {
    let mut a = Analysis::default();
    walk_text(command, 0, false, &mut a)?;
    Ok(a)
}

fn options() -> brush_parser::ParserOptions {
    brush_parser::ParserOptions::default()
}

fn walk_text(text: &str, depth: usize, nested: bool, a: &mut Analysis) -> Result<(), String> {
    if depth > MAX_DEPTH {
        a.opaque.push("commands nested too deeply".into());
        return Ok(());
    }
    let mut p = brush_parser::Parser::new(std::io::BufReader::new(text.as_bytes()), &options());
    let program = p.parse_program().map_err(|e| e.to_string())?;
    let mut w = Walker { a, depth, nested };
    for cc in &program.complete_commands {
        w.list(cc);
    }
    Ok(())
}

struct Walker<'a> {
    a: &'a mut Analysis,
    depth: usize,
    nested: bool,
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
        if let Err(e) = walk_text(text, self.depth + 1, true, self.a) {
            self.a.opaque.push(format!("{what} that does not parse: {e}"));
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
        for item in s.prefix.iter().flat_map(|p| p.0.iter()) {
            match item {
                ast::CommandPrefixOrSuffixItem::IoRedirect(r) => redirects.push(r.clone()),
                ast::CommandPrefixOrSuffixItem::AssignmentWord(_, w) => self.substitutions_in(&w.value),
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
        // Code given to `eval` or a shell's `-c` runs too.
        self.inner_code(&argv);
        if !argv.is_empty() {
            self.a.commands.push(SimpleCmd { argv, stdin, nested: self.nested });
        }
    }

    fn inner_code(&mut self, argv: &[Arg]) {
        let Some(name) = argv.first().and_then(Arg::lit) else { return };
        let prog = program_name(name);
        if prog == "eval" {
            let parts: Option<Vec<&str>> = argv[1..].iter().map(Arg::lit).collect();
            match parts {
                Some(p) => self.nested_text(&p.join(" "), "eval code"),
                None => self.a.opaque.push("eval with code that is only known when it runs".into()),
            }
            return;
        }
        if matches!(prog.as_str(), "sh" | "bash" | "zsh" | "dash" | "ksh") {
            if let Some(i) = argv.iter().position(|a| a.lit().is_some_and(|s| s.starts_with('-') && !s.starts_with("--") && s.contains('c'))) {
                match argv.get(i + 1) {
                    Some(Arg::Lit(code)) => self.nested_text(code, &format!("{prog} -c code")),
                    Some(Arg::Unresolved(_)) | None => {
                        self.a.opaque.push(format!("{prog} -c with code that is only known when it runs"))
                    }
                }
            }
        }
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
            "command" | "exec" | "nohup" | "builtin" | "time" | "caffeinate" | "sudo" | "doas" | "nice" | "stdbuf" | "ionice" | "setsid" => {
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
                        if matches!(a, "-u" | "-C" | "-S") {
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
