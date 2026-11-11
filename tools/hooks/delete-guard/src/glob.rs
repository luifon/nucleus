//! Glob expansion with the shells' rules (review finding H6).
//!
//! The guard's own matcher, used for operands of a delete: `*`, `?`,
//! bracket expressions with `!` or `^` negation, ranges and POSIX classes, and
//! zsh's recursive `**/` (bash without `globstar` reads `**` as `*`, which
//! matches a subset, so the zsh reading lists everything either shell
//! deletes). A leading `.` of a name is matched only by a literal `.`; `.` and
//! `..` are never matched. Quoted parts of a word are literal. Options that
//! change globbing (`globdots`, `dotglob`, `nullglob`, `extendedglob`, …) are
//! refused by the walker before expansion.

use crate::deadline;
use std::path::{Path, PathBuf};

/// Most paths one word may expand to.
pub const MAX_MATCHES: usize = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Lit(char),
    Star,
    Quest,
    Class { neg: bool, items: Vec<ClassItem> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClassItem {
    Char(char),
    Range(char, char),
    Named(String),
}

/// One path component of a pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Comp {
    /// No glob character: used as written.
    Literal(String),
    /// `**`: zero or more folders.
    Recursive,
    Pattern(Vec<Tok>),
}

/// A word split into text segments, each glob-active (unquoted) or literal.
pub struct Pattern {
    absolute: bool,
    comps: Vec<Comp>,
    trailing_slash: bool,
}

/// Why a pattern is refused.
pub type Refusal = String;

fn tokenize(segments: &[(String, bool)]) -> Result<Vec<(Tok, bool)>, Refusal> {
    // (token, is_slash) pairs; a literal '/' splits components.
    let mut out: Vec<(Tok, bool)> = Vec::new();
    for (text, active) in segments {
        let chars: Vec<char> = text.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if !active {
                out.push((Tok::Lit(c), c == '/'));
                i += 1;
                continue;
            }
            match c {
                '*' => out.push((Tok::Star, false)),
                '?' => out.push((Tok::Quest, false)),
                '[' => {
                    if let Some((tok, used)) = bracket(&chars[i..])? {
                        out.push((tok, false));
                        i += used;
                        continue;
                    }
                    // No closing bracket in this segment: a literal `[`.
                    out.push((Tok::Lit('['), false));
                }
                '/' => out.push((Tok::Lit('/'), true)),
                _ => out.push((Tok::Lit(c), false)),
            }
            i += 1;
        }
    }
    Ok(out)
}

/// Parse `[...]` at the start of `s`; `None` when it does not close.
fn bracket(s: &[char]) -> Result<Option<(Tok, usize)>, Refusal> {
    let mut i = 1;
    let mut neg = false;
    if matches!(s.get(i), Some('!' | '^')) {
        neg = true;
        i += 1;
    }
    let mut items = Vec::new();
    let mut first = true;
    loop {
        let Some(&c) = s.get(i) else {
            return Ok(None);
        };
        if c == ']' && !first {
            return Ok(Some((Tok::Class { neg, items }, i + 1)));
        }
        first = false;
        if c == '/' {
            return Ok(None);
        }
        if c == '[' && s.get(i + 1) == Some(&':') {
            let rest: String = s[i + 2..].iter().collect();
            let Some(end) = rest.find(":]") else {
                return Err("a bracket expression with an unterminated [: class".into());
            };
            let name = rest[..end].to_string();
            if !matches!(
                name.as_str(),
                "alpha" | "digit" | "alnum" | "upper" | "lower" | "space" | "punct" | "xdigit"
                    | "blank" | "cntrl" | "graph" | "print"
            ) {
                return Err(format!("the character class [:{name}:] is not known to the guard"));
            }
            items.push(ClassItem::Named(name));
            i += 2 + end + 2;
            continue;
        }
        if c == '[' && matches!(s.get(i + 1), Some('.' | '=')) {
            return Err("collating elements ([. .] and [= =]) are not read by the guard".into());
        }
        if s.get(i + 1) == Some(&'-') && s.get(i + 2).is_some_and(|n| *n != ']') {
            items.push(ClassItem::Range(c, s[i + 2]));
            i += 3;
            continue;
        }
        items.push(ClassItem::Char(c));
        i += 1;
    }
}

fn named(name: &str, c: char) -> bool {
    match name {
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
        _ => false,
    }
}

fn class_has(items: &[ClassItem], c: char) -> bool {
    items.iter().any(|it| match it {
        ClassItem::Char(x) => *x == c,
        ClassItem::Range(a, b) => *a <= c && c <= *b,
        ClassItem::Named(n) => named(n, c),
    })
}

fn match_toks(p: &[Tok], s: &[char]) -> bool {
    // Iterative wildcard matching with backtracking on the last star.
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        match p.get(pi) {
            Some(Tok::Star) => {
                star = Some((pi, si));
                pi += 1;
                continue;
            }
            Some(Tok::Quest) => {
                pi += 1;
                si += 1;
                continue;
            }
            Some(Tok::Lit(c)) if *c == s[si] => {
                pi += 1;
                si += 1;
                continue;
            }
            Some(Tok::Class { neg, items }) if class_has(items, s[si]) != *neg => {
                pi += 1;
                si += 1;
                continue;
            }
            _ => {}
        }
        match star {
            Some((sp, ss)) => {
                pi = sp + 1;
                si = ss + 1;
                star = Some((sp, ss + 1));
            }
            None => return false,
        }
    }
    p[pi..].iter().all(|t| *t == Tok::Star)
}

/// Does one name match one component pattern (leading-dot rule included)?
fn name_matches(toks: &[Tok], name: &str) -> bool {
    if name == "." || name == ".." {
        return false;
    }
    let chars: Vec<char> = name.chars().collect();
    if chars.first() == Some(&'.') && toks.first() != Some(&Tok::Lit('.')) {
        return false;
    }
    match_toks(toks, &chars)
}

impl Pattern {
    /// Build from parsed word segments. `Ok(None)` when the word has no glob.
    pub fn new(segments: &[(String, bool)]) -> Result<Option<Pattern>, Refusal> {
        let has_glob = segments
            .iter()
            .any(|(s, a)| *a && s.contains(['*', '?', '[']));
        if !has_glob {
            return Ok(None);
        }
        let toks = tokenize(segments)?;
        let absolute = matches!(toks.first(), Some((_, true)));
        let trailing_slash = toks.len() > 1 && matches!(toks.last(), Some((_, true)));
        let mut comps = Vec::new();
        let mut cur: Vec<Tok> = Vec::new();
        let flush = |cur: &mut Vec<Tok>, comps: &mut Vec<Comp>| -> Result<(), Refusal> {
            if cur.is_empty() {
                return Ok(());
            }
            let toks = std::mem::take(cur);
            if toks.iter().all(|t| matches!(t, Tok::Lit(_))) {
                comps.push(Comp::Literal(
                    toks.iter()
                        .map(|t| match t {
                            Tok::Lit(c) => *c,
                            _ => unreachable!(),
                        })
                        .collect(),
                ));
            } else if toks == [Tok::Star, Tok::Star] {
                comps.push(Comp::Recursive);
            } else if toks.len() >= 3 && toks.iter().take(3).all(|t| *t == Tok::Star) {
                return Err("zsh `***` follows symlinked folders; the guard does not expand it".into());
            } else {
                comps.push(Comp::Pattern(toks));
            }
            Ok(())
        };
        for (t, slash) in toks {
            if slash {
                flush(&mut cur, &mut comps)?;
            } else {
                cur.push(t);
            }
        }
        flush(&mut cur, &mut comps)?;
        Ok(Some(Pattern {
            absolute,
            comps,
            trailing_slash,
        }))
    }

    /// The matching paths, as the shell writes them (relative words stay
    /// relative to `cwd`). Sorted.
    pub fn expand(&self, cwd: &Path) -> Result<Vec<String>, Refusal> {
        let base = if self.absolute {
            PathBuf::from("/")
        } else {
            cwd.to_path_buf()
        };
        let prefix = if self.absolute { "/".to_string() } else { String::new() };
        let mut out = Vec::new();
        self.walk(&base, prefix, 0, &mut out)?;
        out.sort();
        out.dedup();
        Ok(out)
    }

    fn push_match(&self, fs: &Path, shown: String, out: &mut Vec<String>) -> Result<(), Refusal> {
        if std::fs::symlink_metadata(fs).is_err() {
            return Ok(());
        }
        if self.trailing_slash {
            if !fs.is_dir() {
                return Ok(());
            }
            out.push(format!("{shown}/"));
        } else {
            out.push(shown);
        }
        if out.len() > MAX_MATCHES {
            return Err(format!("a glob matches more than {MAX_MATCHES} paths"));
        }
        Ok(())
    }

    fn walk(&self, fs: &Path, shown: String, i: usize, out: &mut Vec<String>) -> Result<(), Refusal> {
        deadline::check()?;
        let join = |shown: &str, name: &str| {
            if shown.is_empty() || shown.ends_with('/') {
                format!("{shown}{name}")
            } else {
                format!("{shown}/{name}")
            }
        };
        let Some(comp) = self.comps.get(i) else {
            return self.push_match(fs, shown, out);
        };
        match comp {
            Comp::Literal(name) => {
                let next = fs.join(name);
                if i + 1 < self.comps.len() && !next.is_dir() {
                    return Ok(());
                }
                self.walk(&next, join(&shown, name), i + 1, out)
            }
            Comp::Recursive => {
                // Zero folders, then every non-hidden folder below, without
                // following symlinks.
                self.walk(fs, shown.clone(), i + 1, out)?;
                for (name, path) in entries(fs) {
                    if name.starts_with('.') {
                        continue;
                    }
                    let is_dir = std::fs::symlink_metadata(&path)
                        .map(|m| m.is_dir())
                        .unwrap_or(false);
                    if is_dir {
                        self.walk(&path, join(&shown, &name), i, out)?;
                    }
                }
                Ok(())
            }
            Comp::Pattern(toks) => {
                for (name, path) in entries(fs) {
                    if name_matches(toks, &name) {
                        if i + 1 < self.comps.len() && !path.is_dir() {
                            continue;
                        }
                        self.walk(&path, join(&shown, &name), i + 1, out)?;
                    }
                }
                Ok(())
            }
        }
    }
}

fn entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    rd.filter_map(|e| e.ok())
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
        .collect()
}

/// Match a plain (all-active) pattern against one name with the shell rules.
pub fn matches(pattern: &str, name: &str) -> bool {
    match tokenize(&[(pattern.to_string(), true)]) {
        Ok(t) => name_matches(&t.into_iter().map(|(t, _)| t).collect::<Vec<_>>(), name),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brackets_and_negation() {
        assert!(matches("[^v]*", "keep"));
        assert!(!matches("[^v]*", "victim"));
        assert!(matches("[!v]*", "other"));
        assert!(matches("[a-c]x", "bx"));
        assert!(matches("[[:digit:]]", "7"));
        assert!(matches("[]]", "]"));
        assert!(!matches("*", ".hidden"));
        assert!(matches(".*", ".hidden"));
        assert!(!matches(".*", ".."));
        assert!(matches("a*b*c", "aXXbYYc"));
    }
}
