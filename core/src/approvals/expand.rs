//! The paths a shell word names, for the protected-file check of the
//! approval hook (review round 3 F1).
//!
//! [`expand_word`] does what bash and zsh do to a word before a program sees
//! it, as far as that is possible without running anything: quote and escape
//! removal, ANSI-C quotes, brace expansion (`{a,b}`, `{1..3}`), `~` and
//! `~user`, variables whose values the command text itself sets (or a few
//! variables of the environment, [`ENV_VARS`]), and command substitutions
//! whose output is fixed ([`super::shell::static_output`]). Each result is a
//! list of characters, each marked glob-active or literal, or holds
//! [`Tok::Any`] where the value is only known when the command runs.
//!
//! [`reach`] then decides whether a word can name a protected file: a word
//! with [`Tok::Any`] counts only when its known part can fall inside a
//! protected path (a literal prefix or suffix, a glob, a folder the command
//! changed to); a word with no known part passes; a word with a glob is matched against every protected path (whether that
//! file exists or not) and expanded against the file system, and every match
//! is checked with symbolic links followed; a literal word is checked as a
//! path. Relative words are resolved against every folder the command may
//! have changed to.

use super::seal::Protected;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// One character of an expanded word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tok {
    /// A character; `true` when it is glob- and brace-active (unquoted).
    Ch(char, bool),
    /// Text that is only known when the command runs (any string, `/`
    /// included).
    Any,
    /// Characters the hook does not know, without `/` (digits of `$$`, the
    /// random part of a `mktemp` name): matched like a glob `*`.
    Wild,
    /// A word break from splitting an unquoted value; only inside
    /// [`expand_word_at`], which returns each part as its own word.
    Split,
}

/// One expanded word.
pub type Word = Vec<Tok>;

/// A variable's possible value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Val {
    Text(String),
    /// Digits only (`$$`, `$?`, `$RANDOM`, an arithmetic result).
    Digits,
    /// A word with [`Tok::Wild`] parts (`X=$(mktemp)`).
    Word(Word),
    Any,
}

/// Variables of the environment whose value the hook takes from its own
/// environment. Claude Code starts the hook and the Bash tool's shell from
/// the same process environment; a shell profile that sets one of these to
/// another value is outside what the hook reads.
pub const ENV_VARS: &[&str] = &["HOME", "USER", "LOGNAME", "TMPDIR", "NUCLEUS_WORKSPACE_ROOT", "CLAUDE_PROJECT_DIR", "CDPATH"];

/// Variables the shell sets to a number.
const DIGIT_VARS: &[&str] = &["RANDOM", "SECONDS", "LINENO", "UID", "EUID", "PPID", "BASHPID", "EPOCHSECONDS", "SHLVL", "SRANDOM"];

/// Most alternatives one word may expand to before it counts as unknown.
const MAX_ALTS: usize = 256;

/// What the command text has set so far, in text order.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    vars: HashMap<String, Vec<Val>>,
    /// The folders the command may be in at this point; `None`: unknown.
    pub cwds: Vec<Option<PathBuf>>,
    /// Inside a branch, a loop, a subshell or a function body: an assignment
    /// adds a possible value instead of replacing the value.
    pub cond: usize,
}

impl Scope {
    pub fn new(cwd: &Path) -> Scope {
        Scope { vars: HashMap::new(), cwds: vec![Some(cwd.to_path_buf())], cond: 0 }
    }

    /// The possible values of `name` at this point.
    pub fn lookup(&self, name: &str) -> Vec<Val> {
        if let Some(v) = self.vars.get(name) {
            return v.clone();
        }
        initial(name, &self.cwds)
    }

    /// `name` is set to one of `vals`.
    pub fn assign(&mut self, name: &str, vals: Vec<Val>) {
        let mut vals = vals;
        if self.cond > 0 {
            let mut cur = self.lookup(name);
            for v in vals {
                if !cur.contains(&v) {
                    cur.push(v);
                }
            }
            vals = cur;
        }
        if vals.len() > MAX_ALTS {
            vals = vec![Val::Any];
        }
        self.vars.insert(name.to_string(), vals);
    }

    /// Replace without the branch rule (a `for` variable inside its body).
    pub fn set_exact(&mut self, name: &str, vals: Vec<Val>) {
        self.vars.insert(name.to_string(), vals);
    }

    /// Restore a saved value (`None`: never set by the text).
    pub fn restore(&mut self, name: &str, saved: Option<Vec<Val>>) {
        match saved {
            Some(v) => {
                self.vars.insert(name.to_string(), v);
            }
            None => {
                self.vars.remove(name);
            }
        }
    }

    pub fn saved(&self, name: &str) -> Option<Vec<Val>> {
        self.vars.get(name).cloned()
    }

    /// The command may now be in one of `dirs` as well.
    pub fn add_cwds(&mut self, dirs: Vec<Option<PathBuf>>) {
        for d in dirs {
            if !self.cwds.contains(&d) {
                self.cwds.push(d);
            }
        }
        if self.cwds.len() > 64 {
            self.cwds.push(None);
        }
    }
}

fn initial(name: &str, cwds: &[Option<PathBuf>]) -> Vec<Val> {
    if name == "PWD" {
        return cwds.iter().map(|c| c.as_ref().map(|p| Val::Text(p.to_string_lossy().into_owned())).unwrap_or(Val::Any)).collect();
    }
    if ENV_VARS.contains(&name) {
        return match std::env::var(name) {
            Ok(v) => vec![Val::Text(v)],
            // An unset CDPATH: `cd` uses the current folder only.
            Err(_) if name == "CDPATH" => vec![Val::Text(String::new())],
            Err(_) => vec![Val::Any],
        };
    }
    if DIGIT_VARS.contains(&name) {
        return vec![Val::Digits];
    }
    vec![Val::Any]
}

/// The home folder of `user`, from the user database.
fn user_home(user: &str) -> Option<String> {
    let name = std::ffi::CString::new(user).ok()?;
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: getpwnam_r writes into `pwd` and `buf`, which outlive the call;
    // `out` is either null or `&mut pwd`.
    let rc = unsafe { libc::getpwnam_r(name.as_ptr(), &mut pwd, buf.as_mut_ptr(), buf.len(), &mut out) };
    if rc != 0 || out.is_null() || pwd.pw_dir.is_null() {
        return None;
    }
    // SAFETY: pw_dir points into `buf`, NUL-terminated by getpwnam_r.
    let dir = unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) };
    Some(dir.to_string_lossy().into_owned())
}

/// A segment before brace expansion: a character, or the alternatives of an
/// expansion (each already a word).
#[derive(Debug, Clone)]
enum Seg {
    Ch(char, bool),
    Alts(Vec<Word>),
}

fn lit_segs(s: &str, out: &mut Vec<Seg>) {
    out.extend(s.chars().map(|c| Seg::Ch(c, false)));
}

/// A value as the shell passes it. Unquoted, bash splits it at white space
/// and globs each part (zsh does neither): the parts are separated by
/// [`Tok::Split`] and their `*`, `?` and `[` are glob-active, the wider of
/// the two readings.
fn val_word(v: &Val, quoted: bool) -> Word {
    match v {
        Val::Text(s) if quoted => s.chars().map(|c| Tok::Ch(c, false)).collect(),
        Val::Text(s) => {
            let mut w = Word::new();
            for (i, part) in s.split_whitespace().enumerate() {
                if i > 0 {
                    w.push(Tok::Split);
                }
                w.extend(part.chars().map(|c| Tok::Ch(c, matches!(c, '*' | '?' | '['))));
            }
            w
        }
        Val::Digits => vec![Tok::Wild],
        Val::Word(w) if quoted || !w.iter().any(|t| matches!(t, Tok::Ch(c, _) if c.is_whitespace() || matches!(c, '*' | '?' | '['))) => {
            w.clone()
        }
        _ => vec![Tok::Any],
    }
}

/// The value an assignment's expanded right side gives (no globbing, no
/// word splitting).
pub fn assigned(alts: &[Word]) -> Vec<Val> {
    alts.iter()
        .map(|w| {
            if w.contains(&Tok::Any) {
                Val::Any
            } else if w.contains(&Tok::Wild) {
                Val::Word(w.iter().map(|t| match t { Tok::Ch(c, _) => Tok::Ch(*c, false), o => o.clone() }).collect())
            } else {
                Val::Text(literal(w).unwrap_or_default())
            }
        })
        .collect()
}

/// The words `raw` (one shell word, as written) can expand to.
pub fn expand_word(raw: &str, scope: &Scope) -> Vec<Word> {
    expand_word_at(raw, scope, 0)
}

pub(crate) fn expand_word_at(raw: &str, scope: &Scope, depth: usize) -> Vec<Word> {
    let Ok(pieces) = brush_parser::word::parse(raw, &brush_parser::ParserOptions::default()) else {
        return vec![vec![Tok::Any]];
    };
    let mut segs = Vec::new();
    pieces_to_segs(&pieces, false, scope, depth, &mut segs);
    let mut words = Vec::new();
    for alt in brace_expand(segs) {
        product(&alt, &mut words);
        if words.len() > MAX_ALTS {
            return vec![vec![Tok::Any]];
        }
    }
    // Each part of a split value is a word the program gets; for the file
    // check each counts as a possible value of this word.
    let mut out = Vec::new();
    for w in words {
        if w.contains(&Tok::Split) {
            out.extend(w.split(|t| *t == Tok::Split).filter(|p| !p.is_empty()).map(<[Tok]>::to_vec));
        } else {
            out.push(w);
        }
    }
    if out.len() > MAX_ALTS {
        return vec![vec![Tok::Any]];
    }
    out
}

fn pieces_to_segs(pieces: &[brush_parser::word::WordPieceWithSource], quoted: bool, scope: &Scope, depth: usize, out: &mut Vec<Seg>) {
    use brush_parser::word::{ParameterExpr, Parameter, SpecialParameter, TildeExpr, WordPiece};
    for p in pieces {
        match &p.piece {
            WordPiece::Text(t) => out.extend(t.chars().map(|c| Seg::Ch(c, !quoted))),
            WordPiece::SingleQuotedText(t) => lit_segs(t, out),
            WordPiece::AnsiCQuotedText(t) => match ansi_c(t) {
                Some(s) => lit_segs(&s, out),
                None => out.push(Seg::Alts(vec![vec![Tok::Any]])),
            },
            WordPiece::DoubleQuotedSequence(inner) | WordPiece::GettextDoubleQuotedSequence(inner) => {
                pieces_to_segs(inner, true, scope, depth, out)
            }
            WordPiece::EscapeSequence(e) => {
                let c = e.strip_prefix('\\').unwrap_or(e);
                if c != "\n" {
                    lit_segs(c, out);
                }
            }
            WordPiece::TildeExpansion(t) => {
                let home = match t {
                    TildeExpr::Home => std::env::var("HOME").ok().filter(|h| !h.is_empty()),
                    TildeExpr::UserHome(u) => user_home(u),
                    TildeExpr::WorkingDir => match scope.cwds.as_slice() {
                        [Some(c)] => Some(c.to_string_lossy().into_owned()),
                        _ => None,
                    },
                    _ => None,
                };
                match home {
                    Some(h) => lit_segs(&h, out),
                    None => out.push(Seg::Alts(vec![vec![Tok::Any]])),
                }
            }
            WordPiece::ParameterExpansion(expr) => {
                let vals = match expr {
                    ParameterExpr::Parameter { parameter: Parameter::Named(n), indirect: false } => scope.lookup(n),
                    ParameterExpr::Parameter {
                        parameter:
                            Parameter::Special(
                                SpecialParameter::LastExitStatus
                                | SpecialParameter::ProcessId
                                | SpecialParameter::LastBackgroundProcessId
                                | SpecialParameter::PositionalParameterCount,
                            ),
                        indirect: false,
                    } => vec![Val::Digits],
                    _ => vec![Val::Any],
                };
                out.push(Seg::Alts(vals.iter().map(|v| val_word(v, quoted)).collect()));
            }
            WordPiece::CommandSubstitution(s) | WordPiece::BackquotedCommandSubstitution(s) => {
                let w = match super::shell::static_output(s, scope, depth + 1) {
                    Some(SubOut::Text(t)) => {
                        let t = t.trim_end_matches('\n').to_string();
                        val_word(&Val::Text(t), quoted)
                    }
                    Some(SubOut::Word(w)) => w,
                    None => vec![Tok::Any],
                };
                out.push(Seg::Alts(vec![w]));
            }
            WordPiece::ArithmeticExpression(_) => out.push(Seg::Alts(vec![vec![Tok::Wild]])),
        }
    }
}

/// The output of a command substitution the hook can know before it runs.
pub enum SubOut {
    /// Fixed text.
    Text(String),
    /// A pattern (`mktemp`: the template with its `X`s as `*`).
    Word(Word),
}

/// ANSI-C quoted text (`$'…'`) decoded, or `None` for an escape the hook
/// does not read.
fn ansi_c(t: &str) -> Option<String> {
    let mut out = String::new();
    let mut it = t.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let e = it.next()?;
        let num = |it: &mut std::iter::Peekable<std::str::Chars>, radix: u32, max: usize| -> Option<u32> {
            let mut s = String::new();
            while s.len() < max && it.peek().is_some_and(|c| c.is_digit(radix)) {
                s.push(it.next()?);
            }
            if s.is_empty() {
                None
            } else {
                u32::from_str_radix(&s, radix).ok()
            }
        };
        match e {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'e' | 'E' => out.push('\x1b'),
            'f' => out.push('\x0c'),
            'v' => out.push('\x0b'),
            '\\' | '\'' | '"' | '?' => out.push(e),
            'x' => out.push(char::from_u32(num(&mut it, 16, 2)?)?),
            'u' => out.push(char::from_u32(num(&mut it, 16, 4)?)?),
            'U' => out.push(char::from_u32(num(&mut it, 16, 8)?)?),
            '0'..='7' => {
                let mut s = String::from(e);
                while s.len() < 3 && it.peek().is_some_and(|c| ('0'..='7').contains(c)) {
                    s.push(it.next()?);
                }
                out.push(char::from_u32(u32::from_str_radix(&s, 8).ok()?)?);
            }
            'c' => {
                let x = it.next()?;
                out.push(char::from_u32((x.to_ascii_uppercase() as u32) ^ 0x40)?);
            }
            _ => return None,
        }
    }
    Some(out)
}

/// Brace expansion of active `{a,b}` and `{x..y}` (bash and zsh).
fn brace_expand(segs: Vec<Seg>) -> Vec<Vec<Seg>> {
    let mut out = Vec::new();
    brace_rec(segs, &mut out);
    out
}

fn brace_rec(segs: Vec<Seg>, out: &mut Vec<Vec<Seg>>) {
    if out.len() > MAX_ALTS {
        return;
    }
    let active = |s: &Seg, c: char| matches!(s, Seg::Ch(x, true) if *x == c);
    // The first `{` with a matching `}` that holds a `,` at its depth or a
    // `..` sequence.
    for open in 0..segs.len() {
        if !active(&segs[open], '{') {
            continue;
        }
        let mut depth = 0usize;
        let mut commas = Vec::new();
        let mut close = None;
        for (i, s) in segs.iter().enumerate().skip(open + 1) {
            if active(s, '{') {
                depth += 1;
            } else if active(s, '}') {
                if depth == 0 {
                    close = Some(i);
                    break;
                }
                depth -= 1;
            } else if depth == 0 && active(s, ',') {
                commas.push(i);
            }
        }
        let Some(close) = close else { continue };
        let pre = &segs[..open];
        let post = &segs[close + 1..];
        let mut parts: Vec<Vec<Seg>> = Vec::new();
        if commas.is_empty() {
            match sequence(&segs[open + 1..close]) {
                Some(items) => parts = items.into_iter().map(|s| s.chars().map(|c| Seg::Ch(c, false)).collect()).collect(),
                None => continue,
            }
        } else {
            let mut start = open + 1;
            for c in commas.iter().copied().chain([close]) {
                parts.push(segs[start..c].to_vec());
                start = c + 1;
            }
        }
        for part in parts {
            let mut v = pre.to_vec();
            v.extend(part);
            v.extend_from_slice(post);
            brace_rec(v, out);
        }
        return;
    }
    out.push(segs);
}

/// `x..y[..step]` of numbers or single letters.
fn sequence(inner: &[Seg]) -> Option<Vec<String>> {
    let text: String = inner.iter().map(|s| match s { Seg::Ch(c, _) => Some(*c), Seg::Alts(_) => None }).collect::<Option<String>>()?;
    let parts: Vec<&str> = text.split("..").collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let step: i64 = match parts.get(2) {
        Some(s) => s.parse::<i64>().ok()?.abs().max(1),
        None => 1,
    };
    if let (Ok(a), Ok(b)) = (parts[0].parse::<i64>(), parts[1].parse::<i64>()) {
        let n = (a - b).abs() / step + 1;
        if n as usize > MAX_ALTS {
            return Some(vec!["*".into()]); // too many: counted as a pattern below
        }
        let width = if parts[0].starts_with('0') || parts[1].starts_with('0') { parts[0].len().max(parts[1].len()) } else { 0 };
        let mut v = Vec::new();
        let mut x = a;
        loop {
            v.push(format!("{x:0width$}"));
            if x == b {
                break;
            }
            x += if a < b { step } else { -step };
            if (a < b && x > b) || (a > b && x < b) {
                break;
            }
        }
        return Some(v);
    }
    let (a, b) = (parts[0].chars().collect::<Vec<_>>(), parts[1].chars().collect::<Vec<_>>());
    if a.len() == 1 && b.len() == 1 && a[0].is_ascii_alphabetic() && b[0].is_ascii_alphabetic() {
        let (x, y) = (a[0] as u32, b[0] as u32);
        let range: Vec<u32> = if x <= y { (x..=y).step_by(step as usize).collect() } else { (y..=x).rev().step_by(step as usize).collect() };
        return Some(range.into_iter().filter_map(char::from_u32).map(String::from).collect());
    }
    None
}

/// Every word a segment list makes (one per choice of each alternative).
fn product(segs: &[Seg], out: &mut Vec<Word>) {
    let mut acc: Vec<Word> = vec![Vec::new()];
    for s in segs {
        match s {
            Seg::Ch(c, a) => acc.iter_mut().for_each(|w| w.push(Tok::Ch(*c, *a))),
            Seg::Alts(alts) => {
                let mut next = Vec::new();
                for w in &acc {
                    for a in alts {
                        let mut x = w.clone();
                        x.extend(a.iter().cloned());
                        next.push(x);
                    }
                }
                if next.len() > MAX_ALTS {
                    out.push(vec![Tok::Any]);
                    return;
                }
                acc = next;
            }
        }
    }
    out.extend(acc);
}

/// The text of a word without unknown parts, or `None`.
pub fn literal(w: &Word) -> Option<String> {
    w.iter().map(|t| match t { Tok::Ch(c, _) => Some(*c), _ => None }).collect()
}

/// Whether the word holds an active glob character or a [`Tok::Wild`].
pub fn has_glob(w: &Word) -> bool {
    w.iter().any(|t| matches!(t, Tok::Ch('*' | '?' | '[', true) | Tok::Wild))
}

/// The values a `for` loop word gives its variable: the word, and for a
/// glob every existing match (bash keeps a glob that matches nothing).
pub fn loop_values(w: &Word, cwds: &[Option<PathBuf>]) -> Vec<Val> {
    if w.contains(&Tok::Any) {
        return vec![Val::Any];
    }
    if w.contains(&Tok::Wild) {
        return vec![Val::Word(w.clone())];
    }
    let text = literal(w).unwrap_or_default();
    if !has_glob(w) {
        return vec![Val::Text(text)];
    }
    let mut out = vec![Val::Text(text)];
    for found in glob_matches(w, cwds) {
        match found {
            Some(paths) => out.extend(paths.into_iter().map(|p| Val::Text(p.to_string_lossy().into_owned()))),
            None => return vec![Val::Any],
        }
        if out.len() > MAX_ALTS {
            return vec![Val::Any];
        }
    }
    out
}

/// The existing paths a glob word matches, per folder it is relative to
/// (`None`: the folder is unknown or the glob cannot be expanded).
fn glob_matches(w: &Word, cwds: &[Option<PathBuf>]) -> Vec<Option<Vec<PathBuf>>> {
    let absolute = matches!(w.first(), Some(Tok::Ch('/', _)));
    let bases: Vec<Option<PathBuf>> = if absolute { vec![Some(PathBuf::from("/"))] } else { cwds.to_vec() };
    bases
        .into_iter()
        .map(|b| {
            let b = b?;
            let mut toks: Vec<Tok> = Vec::new();
            if !absolute {
                toks.extend(b.to_string_lossy().chars().map(|c| Tok::Ch(c, false)));
                toks.push(Tok::Ch('/', false));
            }
            toks.extend(w.iter().cloned());
            GlobPath::new(&toks).ok()?.expand().ok()
        })
        .collect()
}

/// The folders `cd WORD` may change to (`None`: unknown), with `CDPATH`.
pub fn cd_targets(alts: &[Word], scope: &Scope) -> Vec<Option<PathBuf>> {
    let mut out = Vec::new();
    let cdpath: Vec<Option<String>> = scope
        .lookup("CDPATH")
        .into_iter()
        .flat_map(|v| match v {
            Val::Text(t) => t.split(':').filter(|s| !s.is_empty()).map(|s| Some(s.to_string())).collect::<Vec<_>>(),
            _ => vec![None],
        })
        .collect();
    for w in alts {
        if w.iter().any(|t| matches!(t, Tok::Any | Tok::Wild)) {
            out.push(None);
            continue;
        }
        let text = literal(w).unwrap_or_default();
        if text == "-" {
            continue; // the previous folder: already listed
        }
        let paths: Vec<Option<PathBuf>> = if has_glob(w) {
            glob_matches(w, &scope.cwds).into_iter().flat_map(|m| match m {
                Some(v) => v.into_iter().map(Some).collect::<Vec<_>>(),
                None => vec![None],
            }).collect()
        } else if text.starts_with('/') {
            vec![Some(PathBuf::from(&text))]
        } else {
            let mut v: Vec<Option<PathBuf>> = scope.cwds.iter().map(|c| c.as_ref().map(|c| c.join(&text))).collect();
            if !text.starts_with("./") && !text.starts_with("../") && text != "." && text != ".." {
                for c in &cdpath {
                    v.push(c.as_ref().map(|c| Path::new(c).join(&text)));
                }
            }
            v
        };
        out.extend(paths);
    }
    out
}

// ── reach: can a word name a protected file? ─────────────────────────────

/// The answer for one word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    /// It cannot name a protected file.
    No,
    /// It names (or its glob can match) a protected file; why.
    Hit(String),
    /// The hook cannot tell which files it names; why.
    Unknown(String),
}

/// Most directory entries a glob may read before it counts as unknown.
const MAX_GLOB_ENTRIES: usize = 20_000;

/// Can `w`, resolved against `cwds`, name a file `p` protects? `write`:
/// checked as a write (every protected file) instead of a read (the
/// secrets). `start`: the folder the command starts in.
///
/// A word with a part that is only known when the command runs
/// ([`Tok::Any`]), or relative to a folder that is only known then, is
/// refused only when its known part can fall inside a protected path
/// ([`partial_hit`]); a word with no known part passes, as a script file
/// the session runs does (the ADR-041 residual).
pub fn reach(w: &Word, cwds: &[Option<PathBuf>], start: &Path, p: &Protected, write: bool) -> Reach {
    let shown = show(w);
    let absolute = matches!(w.first(), Some(Tok::Ch('/', _)));
    let unknown_base = !absolute && cwds.iter().any(Option::is_none);
    if w.contains(&Tok::Any) || unknown_base {
        if let Some(why) = partial_hit(w, cwds, start, p, write) {
            return Reach::Hit(format!("`{shown}` {why}"));
        }
        if w.contains(&Tok::Any) {
            return Reach::No;
        }
    }
    let bases: Vec<PathBuf> = if absolute { vec![PathBuf::from("/")] } else { cwds.iter().flatten().cloned().collect() };
    let hit = |path: &Path| if write { p.write_hit(path) } else { p.read_hit(path) };
    for base in &bases {
        // The word as written (bash keeps a glob that matches nothing).
        if let Some(text) = literal(w) {
            if let Some(why) = hit(&base.join(&text)) {
                return Reach::Hit(why);
            }
        }
        if !has_glob(w) {
            continue;
        }
        let mut toks: Vec<Tok> = Vec::new();
        if !absolute {
            toks.extend(base.to_string_lossy().chars().map(|c| Tok::Ch(c, false)));
            toks.push(Tok::Ch('/', false));
        }
        toks.extend(w.iter().cloned());
        let pat = match GlobPath::new(&toks) {
            Ok(g) => g,
            Err(e) => return Reach::Unknown(format!("`{shown}`: {e}")),
        };
        if let Some(why) = pat.could_name(p, write) {
            return Reach::Hit(format!("`{shown}` can match {why}"));
        }
        match pat.expand() {
            Ok(found) => {
                for f in found {
                    if let Some(why) = hit(&f) {
                        return Reach::Hit(format!("`{shown}` matches {}: {why}", f.display()));
                    }
                }
            }
            Err(e) => return Reach::Unknown(format!("`{shown}`: {e}")),
        }
    }
    Reach::No
}

/// Is any protected path inside one of `roots` (a `find -exec` with `{}`)?
pub fn reach_under(roots: &[Word], cwds: &[Option<PathBuf>], start: &Path, p: &Protected, write: bool) -> Reach {
    let entries = entries_for(p, write);
    for r in roots {
        let shown = show(r);
        let absolute = matches!(r.first(), Some(Tok::Ch('/', _)));
        let partial = r.contains(&Tok::Any) || has_glob(r) || (!absolute && cwds.iter().any(Option::is_none));
        if partial {
            if no_known_part(r) {
                if let Some(c) = (!absolute).then(|| cd_into_protected(cwds, start, &entries, write)).flatten() {
                    return Reach::Hit(format!("find searches `{shown}` relative to {}, which holds files the approvals depend on", c.display()));
                }
                continue;
            }
            for pat in patterns(r, cwds) {
                let m = items(&pat);
                if let Some(e) = entries.iter().find(|e| names_path(&m, &e.to_string_lossy(), true)) {
                    return Reach::Hit(format!("find can search `{shown}`, which can hold {}", e.display()));
                }
            }
            continue;
        }
        let text = literal(r).unwrap_or_default();
        let bases: Vec<PathBuf> =
            if absolute { vec![PathBuf::from(&text)] } else { cwds.iter().flatten().map(|c| c.join(&text)).collect() };
        for b in bases {
            for root in [b.clone(), super::seal::canonical_prefix(&b)] {
                if let Some(e) = entries.iter().find(|e| e.starts_with(&root)) {
                    return Reach::Hit(format!("find searches {}, which holds {}", root.display(), e.display()));
                }
            }
        }
    }
    Reach::No
}

// ── words with parts that are only known when the command runs ───────────

fn entries_for(p: &Protected, write: bool) -> Vec<&PathBuf> {
    if write {
        p.no_read.iter().chain(p.no_write.iter()).collect()
    } else {
        p.no_read.iter().collect()
    }
}

/// A word whose known characters are only `/` and `.` (`"$f"`, `./$f`,
/// `$d/$f`, xargs input): nothing of it is known.
fn no_known_part(w: &Word) -> bool {
    w.iter().all(|t| matches!(t, Tok::Ch('/' | '.', _) | Tok::Any | Tok::Wild))
}

/// A folder the command changed to (not `start`) that holds a protected
/// path or is inside one.
fn cd_into_protected(cwds: &[Option<PathBuf>], start: &Path, entries: &[&PathBuf], write: bool) -> Option<PathBuf> {
    cwds.iter().flatten().filter(|c| c.as_path() != start).find_map(|c| {
        for cand in [c.clone(), super::seal::canonical_prefix(c)] {
            let holds = entries.iter().any(|e| cand.starts_with(e) || e.parent() == Some(cand.as_path()));
            if holds || (write && cand.file_name().is_some_and(|n| n == ".claude")) {
                return Some(c.clone());
            }
        }
        None
    })
}

/// Why `w` (holding [`Tok::Any`], or relative to an unknown folder) can
/// name a protected file, if its known part allows it.
fn partial_hit(w: &Word, cwds: &[Option<PathBuf>], start: &Path, p: &Protected, write: bool) -> Option<String> {
    let entries = entries_for(p, write);
    let absolute = matches!(w.first(), Some(Tok::Ch('/', _)));
    if no_known_part(w) {
        if absolute {
            return None;
        }
        return cd_into_protected(cwds, start, &entries, write)
            .map(|c| format!("is relative to {}, which holds files the approvals depend on", c.display()));
    }
    for pat in patterns(w, cwds) {
        let m = items(&pat);
        if let Some(e) = entries.iter().find(|e| names_path(&m, &e.to_string_lossy(), false)) {
            return Some(format!("can name {}, a file the approvals depend on", e.display()));
        }
        if !write {
            continue;
        }
        let comps: Vec<&[Tok]> = pat.split(|t| matches!(t, Tok::Ch('/', _))).filter(|c| !c.is_empty()).collect();
        let Some(last) = comps.last() else { continue };
        if let Some(n) = p.names.iter().find(|n| comp_could_start_partial(last, n)) {
            return Some(format!("can name a file named like an approvals file ({n})"));
        }
        let parent_claude = comps.len() >= 2 && {
            let parent = comps[comps.len() - 2];
            parent.contains(&Tok::Any) || parse_comp(parent).is_ok_and(|c| comp_could_be(&c, ".claude"))
        };
        if parent_claude && comp_could_start_partial(last, "settings") {
            return Some("can name a Claude Code settings file, which holds the approval hook".into());
        }
    }
    None
}

/// The absolute patterns `w` stands for: the word itself when it is
/// absolute or starts with an unknown part (which can hold any folder);
/// else the word after each folder the command may be in, an unknown folder
/// as an unknown part. Each pattern also with its literal leading folders
/// resolved through symbolic links.
fn patterns(w: &Word, cwds: &[Option<PathBuf>]) -> Vec<Word> {
    let mut out: Vec<Word> = Vec::new();
    let absolute = matches!(w.first(), Some(Tok::Ch('/', _)));
    if absolute || w.first() == Some(&Tok::Any) {
        out.push(normalize(w));
    } else {
        for c in cwds {
            let mut t: Word = match c {
                Some(c) => c.to_string_lossy().chars().map(|ch| Tok::Ch(ch, false)).collect(),
                None => vec![Tok::Any],
            };
            t.push(Tok::Ch('/', false));
            t.extend(w.iter().cloned());
            out.push(normalize(&t));
        }
    }
    let mut extra = Vec::new();
    for pat in &out {
        // The leading folders made only of literal characters.
        let known = pat.iter().position(|t| !matches!(t, Tok::Ch(c, a) if !(*a && matches!(c, '*' | '?' | '[')))).unwrap_or(pat.len());
        let Some(slash) = pat[..known].iter().rposition(|t| matches!(t, Tok::Ch('/', _))) else { continue };
        if slash == 0 || !matches!(pat.first(), Some(Tok::Ch('/', _))) {
            continue;
        }
        let dir = PathBuf::from(literal(&pat[..slash].to_vec()).unwrap_or_default());
        let canon = super::seal::canonical_prefix(&dir);
        if canon != dir {
            let mut t: Word = canon.to_string_lossy().chars().map(|ch| Tok::Ch(ch, false)).collect();
            t.extend(pat[slash..].iter().cloned());
            extra.push(t);
        }
    }
    out.extend(extra);
    out
}

/// `.` and empty components removed, `..` folded into a preceding
/// component without an unknown part.
fn normalize(w: &Word) -> Word {
    let absolute = matches!(w.first(), Some(Tok::Ch('/', _)));
    let mut comps: Vec<&[Tok]> = Vec::new();
    for c in w.split(|t| matches!(t, Tok::Ch('/', _))) {
        let text = literal(&c.to_vec());
        match text.as_deref() {
            Some("") | Some(".") => {}
            Some("..") if comps.last().is_some_and(|l| !l.contains(&Tok::Any)) => {
                comps.pop();
            }
            _ => comps.push(c),
        }
    }
    let mut out = Word::new();
    for (i, c) in comps.iter().enumerate() {
        if i > 0 || absolute {
            out.push(Tok::Ch('/', false));
        }
        out.extend(c.iter().cloned());
    }
    out
}

/// One element of a pattern over a whole path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum M {
    Lit(char),
    /// `?` or `[…]`: one character, never `/`.
    One(G),
    /// `*` or [`Tok::Wild`]: characters without `/`.
    Star,
    /// [`Tok::Any`]: any characters, `/` included.
    Any,
}

fn items(w: &Word) -> Vec<M> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < w.len() {
        match &w[i] {
            // `Split` never leaves expand_word_at; counted as unknown text.
            Tok::Any | Tok::Split => out.push(M::Any),
            Tok::Wild | Tok::Ch('*', true) => out.push(M::Star),
            Tok::Ch('?', true) => out.push(M::One(G::Quest)),
            Tok::Ch('[', true) => {
                let rest: Vec<(char, bool)> = w[i..]
                    .iter()
                    .map_while(|t| match t {
                        Tok::Ch(c, a) if *c != '/' => Some((*c, *a)),
                        _ => None,
                    })
                    .collect();
                match bracket(&rest) {
                    Some((g, used)) => {
                        out.push(M::One(g));
                        i += used;
                        continue;
                    }
                    None => out.push(M::Lit('[')),
                }
            }
            Tok::Ch(c, _) => out.push(M::Lit(*c)),
        }
        i += 1;
    }
    out
}

/// A position in the pattern, and whether a literal `/` of the pattern has
/// matched a `/` of the target on the way there.
type St = (usize, bool);

fn m_close(m: &[M], states: &mut Vec<St>) {
    let mut i = 0;
    while i < states.len() {
        let (s, a) = states[i];
        if matches!(m.get(s), Some(M::Star | M::Any)) && !states.contains(&(s + 1, a)) {
            states.push((s + 1, a));
        }
        i += 1;
    }
}

/// One character of the target; `inner`: a character of the target itself
/// (not the `/` after it), whose `/` can anchor the match.
fn m_step(m: &[M], states: &[St], c: char, inner: bool) -> Vec<St> {
    let mut next = Vec::new();
    for &(s, a) in states {
        let to = match m.get(s) {
            Some(M::Any) => (s, a),
            Some(M::Star) if c != '/' => (s, a),
            Some(M::One(g)) if c != '/' && g_matches(g, c) => (s + 1, a),
            Some(M::Lit(x)) if *x == c => (s + 1, a || (inner && c == '/')),
            _ => continue,
        };
        if !next.contains(&to) {
            next.push(to);
        }
    }
    m_close(m, &mut next);
    next
}

/// Can the pattern name `target` or a path inside it, with a literal `/`
/// of the pattern on a `/` of `target` (a known part of the word placed in
/// the protected path)? `ancestors`: also a folder that holds `target` (the
/// folders find searches).
fn names_path(m: &[M], target: &str, ancestors: bool) -> bool {
    let mut states: Vec<St> = vec![(0, false)];
    m_close(m, &mut states);
    let accepts = |st: &[St]| st.contains(&(m.len(), true));
    for (i, c) in target.chars().enumerate() {
        if ancestors && c == '/' && i > 0 && accepts(&states) {
            return true;
        }
        states = m_step(m, &states, c, true);
        if states.is_empty() {
            return false;
        }
    }
    if accepts(&states) {
        return true;
    }
    states.retain(|(_, a)| *a);
    !m_step(m, &states, '/', false).is_empty()
}

/// Can a last path component that may hold unknown parts start with
/// `prefix`? An unknown part can hold `/`, so a component that starts with
/// one is decided by its known text after it: it must contain `prefix`.
fn comp_could_start_partial(comp: &[Tok], prefix: &str) -> bool {
    match comp.iter().position(|t| *t == Tok::Any) {
        None => {
            let toks: Vec<Tok> = comp.iter().map(|t| if *t == Tok::Wild { Tok::Ch('*', true) } else { t.clone() }).collect();
            parse_comp(&toks).is_ok_and(|c| comp_could_start(&c, prefix))
        }
        Some(0) => comp
            .split(|t| *t == Tok::Any)
            .any(|chunk| literal(&chunk.iter().map(|t| if *t == Tok::Wild { Tok::Ch('*', false) } else { t.clone() }).collect()).is_some_and(|s| s.contains(prefix))),
        Some(k) => {
            let mut m = items(&comp[..k].to_vec());
            m.push(M::Any);
            let mut states: Vec<St> = vec![(0, false)];
            m_close(&m, &mut states);
            for c in prefix.chars() {
                states = m_step(&m, &states, c, false);
                if states.is_empty() {
                    return false;
                }
            }
            true
        }
    }
}

/// A word for messages.
pub fn show(w: &Word) -> String {
    w.iter().map(|t| match t { Tok::Ch(c, _) => c.to_string(), Tok::Any => "…".into(), Tok::Wild => "*".into(), Tok::Split => " ".into() }).collect()
}

// ── glob paths ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum G {
    Lit(char),
    Star,
    Quest,
    Class { neg: bool, items: Vec<(char, char)>, named: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Comp {
    Lit(String),
    /// `**` (zsh, and bash with globstar): zero or more folders.
    Rec,
    Pat(Vec<G>),
}

/// An absolute path pattern, split into components.
#[derive(Debug, Clone)]
struct GlobPath {
    comps: Vec<Comp>,
}

fn named_class(n: &str, c: char) -> bool {
    match n {
        "alpha" => c.is_alphabetic(),
        "digit" => c.is_ascii_digit(),
        "alnum" => c.is_alphanumeric(),
        "upper" => c.is_uppercase(),
        "lower" => c.is_lowercase(),
        "space" => c.is_whitespace(),
        "blank" => c == ' ' || c == '\t',
        "punct" => c.is_ascii_punctuation(),
        "xdigit" => c.is_ascii_hexdigit(),
        "cntrl" => c.is_control(),
        "graph" => !c.is_whitespace() && !c.is_control(),
        "print" => !c.is_control(),
        _ => true, // an unknown class: counted as matching (the wider reading)
    }
}

fn g_matches(g: &G, c: char) -> bool {
    match g {
        G::Lit(x) => *x == c,
        G::Star | G::Quest => true,
        G::Class { neg, items, named } => {
            let inside = items.iter().any(|(a, b)| *a <= c && c <= *b) || named.iter().any(|n| named_class(n, c));
            inside != *neg
        }
    }
}

/// The positions reachable after the stars at `states`.
fn close(p: &[G], states: &mut Vec<usize>) {
    let mut i = 0;
    while i < states.len() {
        let s = states[i];
        if p.get(s) == Some(&G::Star) && !states.contains(&(s + 1)) {
            states.push(s + 1);
        }
        i += 1;
    }
}

fn step(p: &[G], states: &[usize], c: char) -> Vec<usize> {
    let mut next = Vec::new();
    for &s in states {
        let to = match p.get(s) {
            Some(G::Star) => s,
            Some(g) if g_matches(g, c) => s + 1,
            _ => continue,
        };
        if !next.contains(&to) {
            next.push(to);
        }
    }
    close(p, &mut next);
    next
}

/// Does the pattern match all of `name` (`whole`) or some name that starts
/// with `name` (`!whole`)? A leading `.` is matched only by a literal `.`.
fn comp_matches(p: &[G], name: &str, whole: bool) -> bool {
    if whole && (name == "." || name == "..") {
        return false;
    }
    if name.starts_with('.') && p.first() != Some(&G::Lit('.')) {
        return false;
    }
    let mut states = vec![0];
    close(p, &mut states);
    for c in name.chars() {
        states = step(p, &states, c);
        if states.is_empty() {
            return false;
        }
    }
    if whole {
        states.contains(&p.len())
    } else {
        true
    }
}

fn parse_comp(toks: &[Tok]) -> Result<Comp, String> {
    let chars: Vec<(char, bool)> = toks.iter().map(|t| match t { Tok::Ch(c, a) => (*c, *a), _ => ('*', true) }).collect();
    if !chars.iter().any(|(c, a)| *a && matches!(c, '*' | '?' | '[')) {
        return Ok(Comp::Lit(chars.iter().map(|(c, _)| *c).collect()));
    }
    if chars.len() == 2 && chars.iter().all(|(c, a)| *c == '*' && *a) {
        return Ok(Comp::Rec);
    }
    if chars.len() >= 3 && chars[..3].iter().all(|(c, a)| *c == '*' && *a) {
        return Err("zsh's `***` follows symbolic links; the hook does not expand it".into());
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let (c, active) = chars[i];
        if !active {
            out.push(G::Lit(c));
            i += 1;
            continue;
        }
        match c {
            '*' => {
                if out.last() != Some(&G::Star) {
                    out.push(G::Star);
                }
            }
            '?' => out.push(G::Quest),
            '[' => match bracket(&chars[i..]) {
                Some((g, used)) => {
                    out.push(g);
                    i += used;
                    continue;
                }
                None => out.push(G::Lit('[')),
            },
            _ => out.push(G::Lit(c)),
        }
        i += 1;
    }
    Ok(Comp::Pat(out))
}

/// `[…]` at the start of `s`; `None` when it does not close.
fn bracket(s: &[(char, bool)]) -> Option<(G, usize)> {
    let mut i = 1;
    let mut neg = false;
    if matches!(s.get(i), Some(('!' | '^', _))) {
        neg = true;
        i += 1;
    }
    let mut items = Vec::new();
    let mut named = Vec::new();
    let mut first = true;
    loop {
        let (c, _) = *s.get(i)?;
        if c == ']' && !first {
            return Some((G::Class { neg, items, named }, i + 1));
        }
        first = false;
        if c == '[' && matches!(s.get(i + 1), Some((':' | '.' | '=', _))) {
            let rest: String = s[i + 2..].iter().map(|(c, _)| *c).collect();
            let end = rest.find([':', '.', '=']).filter(|e| rest[e + 1..].starts_with(']'))?;
            // `[.x.]` and `[=x=]`: counted as any character.
            named.push(if s[i + 1].0 == ':' { rest[..end].to_string() } else { "?".into() });
            i += 2 + end + 2;
            continue;
        }
        if matches!(s.get(i + 1), Some(('-', _))) && s.get(i + 2).is_some_and(|(n, _)| *n != ']') {
            items.push((c, s[i + 2].0));
            i += 3;
            continue;
        }
        items.push((c, c));
        i += 1;
    }
}

impl GlobPath {
    /// From the characters of an absolute path pattern.
    fn new(toks: &[Tok]) -> Result<GlobPath, String> {
        let mut comps: Vec<Comp> = Vec::new();
        for part in toks.split(|t| matches!(t, Tok::Ch('/', _))) {
            if part.is_empty() {
                continue;
            }
            match parse_comp(part)? {
                Comp::Lit(s) if s == "." => {}
                Comp::Lit(s) if s == ".." => {
                    comps.pop();
                }
                c => comps.push(c),
            }
        }
        Ok(GlobPath { comps })
    }

    /// The pattern with its literal leading folders resolved through
    /// symbolic links (when they differ).
    fn canonical(&self) -> Option<GlobPath> {
        let n = self.comps.iter().take_while(|c| matches!(c, Comp::Lit(_))).count();
        if n == 0 {
            return None;
        }
        let mut p = PathBuf::from("/");
        for c in &self.comps[..n] {
            if let Comp::Lit(s) = c {
                p.push(s);
            }
        }
        let canon = super::seal::canonical_prefix(&p);
        if canon == p {
            return None;
        }
        let mut comps: Vec<Comp> = canon.components().filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(Comp::Lit(s.to_string_lossy().into_owned())),
            _ => None,
        }).collect();
        comps.extend(self.comps[n..].iter().cloned());
        Some(GlobPath { comps })
    }

    /// Can the pattern name a protected path (a path equal to one or inside
    /// one), a file named like a protected file, or a Claude Code settings
    /// file? Whether those files exist or not.
    fn could_name(&self, p: &Protected, write: bool) -> Option<String> {
        let entries: Vec<&PathBuf> = if write { p.no_read.iter().chain(p.no_write.iter()).collect() } else { p.no_read.iter().collect() };
        for g in std::iter::once(self.clone()).chain(self.canonical()) {
            for e in &entries {
                let ec: Vec<String> = e.components().filter_map(|c| match c {
                    std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                    _ => None,
                }).collect();
                if reaches(&g.comps, &ec) {
                    return Some(format!("{}, a file the approvals depend on", e.display()));
                }
            }
            if !write {
                continue;
            }
            let Some(last) = g.comps.last() else { continue };
            for n in &p.names {
                if comp_could_start(last, n) {
                    return Some(format!("a file named like an approvals file ({n})"));
                }
            }
            let parent = g.comps.len().checked_sub(2).and_then(|i| g.comps.get(i));
            if parent.is_some_and(|c| comp_could_be(c, ".claude")) && comp_could_start(last, "settings") {
                return Some("a Claude Code settings file, which holds the approval hook".into());
            }
        }
        None
    }

    /// The existing paths that match, as the shell would list them.
    fn expand(&self) -> Result<Vec<PathBuf>, String> {
        let mut out = Vec::new();
        let mut budget = MAX_GLOB_ENTRIES;
        walk(&self.comps, PathBuf::from("/"), &mut out, &mut budget)?;
        Ok(out)
    }
}

fn comp_could_be(c: &Comp, name: &str) -> bool {
    match c {
        Comp::Lit(s) => s == name,
        Comp::Rec => true,
        Comp::Pat(p) => comp_matches(p, name, true),
    }
}

fn comp_could_start(c: &Comp, prefix: &str) -> bool {
    match c {
        Comp::Lit(s) => s.starts_with(prefix),
        Comp::Rec => true,
        Comp::Pat(p) => comp_matches(p, prefix, false),
    }
}

/// Does the pattern `pc` name the path `ec`, or a path inside it?
fn reaches(pc: &[Comp], ec: &[String]) -> bool {
    match (pc.first(), ec.first()) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(Comp::Rec), Some(e)) => reaches(&pc[1..], ec) || (!e.starts_with('.') && reaches(pc, &ec[1..])),
        (Some(c), Some(e)) => comp_could_be(c, e) && reaches(&pc[1..], &ec[1..]),
    }
}

fn walk(comps: &[Comp], dir: PathBuf, out: &mut Vec<PathBuf>, budget: &mut usize) -> Result<(), String> {
    let Some(c) = comps.first() else {
        if std::fs::symlink_metadata(&dir).is_ok() {
            out.push(dir);
        }
        return Ok(());
    };
    let rest = &comps[1..];
    match c {
        Comp::Lit(s) => {
            let next = dir.join(s);
            if !rest.is_empty() && !next.is_dir() {
                return Ok(());
            }
            walk(rest, next, out, budget)
        }
        Comp::Rec => {
            walk(rest, dir.clone(), out, budget)?;
            for (name, path) in entries(&dir, budget)? {
                if name.starts_with('.') {
                    continue;
                }
                let is_dir = std::fs::symlink_metadata(&path).map(|m| m.is_dir()).unwrap_or(false);
                if is_dir {
                    walk(comps, path, out, budget)?;
                }
            }
            Ok(())
        }
        Comp::Pat(p) => {
            for (name, path) in entries(&dir, budget)? {
                if comp_matches(p, &name, true) && (rest.is_empty() || path.is_dir()) {
                    walk(rest, path, out, budget)?;
                }
            }
            Ok(())
        }
    }
}

fn entries(dir: &Path, budget: &mut usize) -> Result<Vec<(String, PathBuf)>, String> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Ok(Vec::new()) };
    let mut v = Vec::new();
    for e in rd.flatten() {
        if *budget == 0 {
            return Err(format!("the glob reads more than {MAX_GLOB_ENTRIES} folder entries"));
        }
        *budget -= 1;
        v.push((e.file_name().to_string_lossy().into_owned(), e.path()));
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(raw: &str, scope: &Scope) -> Vec<String> {
        expand_word(raw, scope).iter().map(show).collect()
    }

    #[test]
    fn braces_tilde_quotes_and_escapes() {
        let s = Scope::new(Path::new("/w"));
        let home = std::env::var("HOME").unwrap();
        assert_eq!(one("a{b,c}d", &s), ["abd", "acd"]);
        assert_eq!(one("x{1..3}", &s), ["x1", "x2", "x3"]);
        assert_eq!(one("'{a,b}'", &s), ["{a,b}"]);
        assert_eq!(one("~/x", &s), [format!("{home}/x")]);
        assert_eq!(one("a\\-b", &s), ["a-b"]);
        assert_eq!(one("$'a\\x2db'", &s), ["a-b"]);
        assert_eq!(one("\"$HOME\"/k", &s), [format!("{home}/k")]);
        assert_eq!(one("$X", &s), ["…"]);
    }

    #[test]
    fn globs_match_names_with_the_shell_rules() {
        let p = |s: &str| match parse_comp(&s.chars().map(|c| Tok::Ch(c, true)).collect::<Vec<_>>()).unwrap() {
            Comp::Pat(p) => p,
            other => panic!("{other:?}"),
        };
        assert!(comp_matches(&p("approvals-ke?"), "approvals-key", true));
        assert!(comp_matches(&p("approvals-k[e]y"), "approvals-key", true));
        assert!(comp_matches(&p("approvals-k[!x]y"), "approvals-key", true));
        assert!(!comp_matches(&p("*"), ".env", true));
        assert!(comp_matches(&p(".e*"), ".env", true));
        assert!(comp_matches(&p("reminder-command?.d?"), "reminder-commands", false));
        assert!(!comp_matches(&p("x*"), "reminder-commands", false));
    }

    #[test]
    fn unknown_parts_hit_only_where_the_known_part_places_them() {
        let s = Scope::new(Path::new("/w"));
        let m = |raw: &str| items(&expand_word(raw, &s)[0]);
        let key = "/h/.config/nucleus/approvals-key";
        assert!(names_path(&m("/h/.config/nucleus/$X"), key, false));
        assert!(names_path(&m("$D/approvals-key"), key, false));
        assert!(names_path(&m("$D/approvals-ke?"), key, false));
        assert!(names_path(&m("$D/.config/nucleus"), key, true));
        assert!(!names_path(&m("$D/.config/nucleus"), key, false));
        // A known part that only shares a suffix with the file name, or
        // that only follows it, does not place the word in the path.
        assert!(!names_path(&m("$f.txt"), key, false));
        assert!(!names_path(&m("$f-key"), key, false));
        assert!(!names_path(&m("$f/x"), key, false));
        assert!(!names_path(&m("/tmp/$X"), key, false));
    }

    #[test]
    fn unquoted_fixed_values_split_into_words_and_keep_their_globs() {
        let mut s = Scope::new(Path::new("/w"));
        s.assign("X", vec![Val::Text("a b*".into())]);
        assert_eq!(one("$X", &s), ["a", "b*"]);
        assert!(has_glob(&expand_word("$X", &s)[1]));
        assert_eq!(one("\"$X\"", &s), ["a b*"]);
        assert!(!has_glob(&expand_word("\"$X\"", &s)[0]));
    }
}
