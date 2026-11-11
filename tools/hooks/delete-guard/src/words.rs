//! Turning one shell word into the strings the shell would pass to a program.
//!
//! The guard only resolves words it can resolve exactly before the command
//! runs: quoted and unquoted text, escapes, `~` and `~/…`, and globs (which
//! it expands against the file system the same way the shell would). A word
//! that contains a parameter expansion, a command substitution, arithmetic,
//! brace expansion or an extended glob is not resolved; the caller decides
//! whether that matters (it does for the operands of a delete).

use brush_parser::word::{self, TildeExpr, WordPiece, WordPieceWithSource};
use brush_parser::ParserOptions;
use std::path::{Path, PathBuf};

/// Why a word cannot be resolved before the command runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unresolved(pub String);

/// The parsed form of one word: a sequence of text segments, each marked as
/// glob-active (unquoted) or literal (quoted or escaped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    segments: Vec<(String, bool)>,
}

impl Parsed {
    /// The word's text after quote removal.
    pub fn text(&self) -> String {
        self.segments.iter().map(|(s, _)| s.as_str()).collect()
    }

    /// True when an unquoted segment holds a glob character.
    pub fn has_glob(&self) -> bool {
        self.segments
            .iter()
            .any(|(s, active)| *active && s.contains(['*', '?', '[']))
    }

}

pub fn options() -> ParserOptions {
    ParserOptions::default()
}

/// Every command substitution (`$(…)`, backticks) inside a word, at any
/// quoting depth. These run when the word is expanded, so the walker parses
/// and checks each of them.
pub fn command_substitutions(raw: &str) -> Result<Vec<String>, Unresolved> {
    let pieces = word::parse(raw, &options())
        .map_err(|e| Unresolved(format!("the word {raw:?} could not be parsed: {e}")))?;
    let mut out = Vec::new();
    collect_substitutions(&pieces, &mut out);
    Ok(out)
}

fn collect_substitutions(pieces: &[WordPieceWithSource], out: &mut Vec<String>) {
    for p in pieces {
        match &p.piece {
            WordPiece::CommandSubstitution(s) | WordPiece::BackquotedCommandSubstitution(s) => {
                out.push(s.clone())
            }
            WordPiece::DoubleQuotedSequence(inner)
            | WordPiece::GettextDoubleQuotedSequence(inner) => collect_substitutions(inner, out),
            WordPiece::ParameterExpansion(expr) => {
                // `${x:-$(cmd)}` runs cmd; its text is in the expression's
                // Debug form only, so check it for a nested substitution.
                let dbg = format!("{expr:?}");
                if dbg.contains("$(") || dbg.contains('`') {
                    out.push(String::from("\u{0}nested"));
                }
            }
            WordPiece::ArithmeticExpression(e)
                if e.value.contains("$(") || e.value.contains('`') =>
            {
                out.push(String::from("\u{0}nested"));
            }
            _ => {}
        }
    }
}

/// Parse a word into literal and glob-active segments.
pub fn parse(raw: &str, home: &Path) -> Result<Parsed, Unresolved> {
    let pieces = word::parse(raw, &options())
        .map_err(|e| Unresolved(format!("the word {raw:?} could not be parsed: {e}")))?;
    let mut segments = Vec::new();
    for p in &pieces {
        piece_segments(&p.piece, raw, home, false, &mut segments)?;
    }
    for (s, active) in &segments {
        if *active {
            check_unquoted(s, raw)?;
        }
    }
    // zsh `=cmd` expansion: an unquoted word that starts with `=` becomes the
    // path of the command `cmd` (`=rm` is `/bin/rm`).
    if let Some((first, true)) = segments.first() {
        if first.starts_with('=') && (first.len() > 1 || segments.len() > 1) {
            return Err(Unresolved(format!(
                "{raw:?} starts with `=`, which zsh expands to the path of a command"
            )));
        }
    }
    Ok(Parsed { segments })
}

fn piece_segments(
    piece: &WordPiece,
    raw: &str,
    home: &Path,
    in_double_quotes: bool,
    out: &mut Vec<(String, bool)>,
) -> Result<(), Unresolved> {
    match piece {
        WordPiece::Text(s) => out.push((s.clone(), !in_double_quotes)),
        WordPiece::SingleQuotedText(s) => out.push((s.clone(), false)),
        WordPiece::EscapeSequence(s) => {
            let lit = s.strip_prefix('\\').unwrap_or(s);
            out.push((lit.to_string(), false));
        }
        WordPiece::DoubleQuotedSequence(inner) => {
            for p in inner {
                piece_segments(&p.piece, raw, home, true, out)?;
            }
        }
        WordPiece::TildeExpansion(TildeExpr::Home) => {
            out.push((home.to_string_lossy().into_owned(), false))
        }
        WordPiece::TildeExpansion(other) => {
            return Err(Unresolved(format!("{raw:?} uses the tilde form {other:?}")))
        }
        WordPiece::AnsiCQuotedText(_) => {
            return Err(Unresolved(format!("{raw:?} uses $'…' quoting")))
        }
        WordPiece::GettextDoubleQuotedSequence(_) => {
            return Err(Unresolved(format!("{raw:?} uses $\"…\" quoting")))
        }
        WordPiece::ParameterExpansion(_) => {
            return Err(Unresolved(format!("{raw:?} contains a variable")))
        }
        WordPiece::CommandSubstitution(_) | WordPiece::BackquotedCommandSubstitution(_) => {
            return Err(Unresolved(format!(
                "{raw:?} contains a command substitution"
            )))
        }
        WordPiece::ArithmeticExpression(_) => {
            return Err(Unresolved(format!(
                "{raw:?} contains an arithmetic expansion"
            )))
        }
    }
    Ok(())
}

/// Unquoted text the guard does not expand itself.
fn check_unquoted(s: &str, raw: &str) -> Result<(), Unresolved> {
    // Extended globs (bash extglob, zsh qualifiers): `*(…)`, `+(…)`, …
    let b = s.as_bytes();
    for i in 0..b.len().saturating_sub(1) {
        if matches!(b[i], b'*' | b'?' | b'+' | b'@' | b'!') && b[i + 1] == b'(' {
            return Err(Unresolved(format!("{raw:?} uses an extended glob")));
        }
    }
    if let Some(open) = s.find('{') {
        let rest = &s[open..];
        if rest.contains('}') && (rest.contains(',') || rest.contains("..")) {
            return Err(Unresolved(format!("{raw:?} uses brace expansion")));
        }
    }
    Ok(())
}

/// The literal text of a word, or why it is not literal. Globs are left as
/// text (use `expand` where the shell would expand them).
pub fn literal(raw: &str, home: &Path) -> Result<String, Unresolved> {
    Ok(parse(raw, home)?.text())
}

/// The strings a word becomes after expansion: one string, or the sorted
/// glob matches. A glob without a match stays as its own text (bash's
/// default; zsh refuses to run the command instead, which deletes nothing).
pub fn expand(raw: &str, home: &Path, cwd: &Path) -> Result<Vec<String>, Unresolved> {
    let parsed = parse(raw, home)?;
    parsed.expand(cwd, false)
}

impl Parsed {
    /// Expand this word; with `noglob` (zsh's precommand modifier) the
    /// glob characters stay literal.
    pub fn expand(&self, cwd: &Path, noglob: bool) -> Result<Vec<String>, Unresolved> {
        if noglob {
            return Ok(vec![self.text()]);
        }
        match crate::glob::Pattern::new(&self.segments).map_err(Unresolved)? {
            None => Ok(vec![self.text()]),
            Some(p) => {
                let out = p.expand(cwd).map_err(Unresolved)?;
                if out.is_empty() {
                    Ok(vec![self.text()])
                } else {
                    Ok(out)
                }
            }
        }
    }
}

/// Lexical absolute path (see `fsx::lexical`).
pub fn absolute(cwd: &Path, rel: &str) -> PathBuf {
    crate::fsx::lexical(cwd, rel)
}

/// `p` with its longest existing prefix canonicalized.
pub fn canonical_prefix(p: &Path) -> PathBuf {
    crate::fsx::canonical_prefix(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        PathBuf::from("/home/u")
    }

    #[test]
    fn quoting_is_removed() {
        assert_eq!(literal("'a b'", &home()).unwrap(), "a b");
        assert_eq!(literal("\"a b\"", &home()).unwrap(), "a b");
        assert_eq!(literal("a\\ b", &home()).unwrap(), "a b");
        assert_eq!(literal("\\rm", &home()).unwrap(), "rm");
        assert_eq!(literal("'r'm", &home()).unwrap(), "rm");
        assert_eq!(literal("~/x", &home()).unwrap(), "/home/u/x");
        assert_eq!(literal("--", &home()).unwrap(), "--");
    }

    #[test]
    fn expansions_are_unresolved() {
        for w in [
            "$X", "\"$X\"", "${X}/a", "$(pwd)/a", "`pwd`", "$((1+1))", "~other/x", "a.{x,y}",
            "*(.)", "+(a|b)",
        ] {
            assert!(literal(w, &home()).is_err(), "{w} should not resolve");
        }
    }

    #[test]
    fn quoted_glob_is_literal() {
        assert!(!parse("'*.txt'", &home()).unwrap().has_glob());
        assert!(!parse("\\*.txt", &home()).unwrap().has_glob());
        assert!(!parse("\"*.txt\"", &home()).unwrap().has_glob());
        assert!(parse("*.txt", &home()).unwrap().has_glob());
        assert!(parse("'a b'/*.txt", &home()).unwrap().has_glob());
    }

    #[test]
    fn finds_command_substitutions() {
        assert_eq!(command_substitutions("a$(rm x)").unwrap(), vec!["rm x"]);
        assert_eq!(command_substitutions("\"$(rm x)\"").unwrap(), vec!["rm x"]);
        assert_eq!(command_substitutions("`rm y`").unwrap(), vec!["rm y"]);
        assert!(command_substitutions("plain").unwrap().is_empty());
    }

    #[test]
    fn zsh_equals_is_unresolved() {
        assert!(literal("=rm", &home()).is_err());
        assert!(literal("'=rm'", &home()).is_ok());
        assert!(literal("=", &home()).is_ok());
        assert!(literal("a=b", &home()).is_ok());
    }

    #[test]
    fn absolute_is_lexical() {
        assert_eq!(
            absolute(Path::new("/a/b"), "../c/./d"),
            PathBuf::from("/a/c/d")
        );
        assert_eq!(absolute(Path::new("/a/b"), "/x"), PathBuf::from("/x"));
    }
}
