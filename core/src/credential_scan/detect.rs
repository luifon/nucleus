//! Where the credentials in a text are (ADR-045 §5).
//!
//! [`Detector::find`] returns byte ranges and kinds, never copies of the
//! values; the caller reads the value from its own text only to compute the
//! fingerprint.

use regex::Regex;
use std::ops::Range;
use std::sync::OnceLock;

/// What a text is, which decides the rules applied to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextClass {
    /// Text a person or the model wrote: a user or assistant message, an
    /// index turn. Every rule applies.
    Prose,
    /// Tool input or output inside a transcript (file contents, command
    /// output, code). The `label: value` rule is not applied, because code
    /// such as `password: String` would match it; the shapes, the `.env`
    /// values, the recovery codes and the known values are.
    Tool,
    /// A vault file. Every rule applies, with the vault detector's own
    /// `label: value` rule unchanged.
    Vault,
}

/// One located credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// Every rule that matched this range, sorted.
    pub kinds: Vec<&'static str>,
    pub range: Range<usize>,
}

pub const KIND_ENV: &str = "env-credential";
pub const KIND_LABELED: &str = "labeled-secret";
pub const KIND_RECOVERY: &str = "recovery-code";
pub const KIND_KNOWN: &str = "known-value";

/// Values shorter than this are not searched as known values.
pub const MIN_KNOWN_LEN: usize = 6;

#[derive(Default)]
pub struct Detector {
    /// `.env` credential values, as one alternation.
    env: Option<Regex>,
    /// The values the first pass found, as one alternation.
    known: Option<Regex>,
}

/// One alternation of the literals (longest first, so the longest literal
/// at a position wins), or `None` when there are none of at least
/// [`MIN_KNOWN_LEN`] characters.
fn alternation<'a>(lits: impl IntoIterator<Item = &'a str>) -> Option<Regex> {
    let mut lits: Vec<&str> = lits.into_iter().filter(|v| v.chars().count() >= MIN_KNOWN_LEN).collect();
    if lits.is_empty() {
        return None;
    }
    lits.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    lits.dedup();
    let pattern = lits.iter().map(|v| regex::escape(v)).collect::<Vec<_>>().join("|");
    Some(
        regex::RegexBuilder::new(&pattern)
            .size_limit(1 << 28)
            .dfa_size_limit(1 << 28)
            .build()
            .expect("literal alternation"),
    )
}

impl Detector {
    /// A detector that also finds every literal of `env_values` (kind
    /// [`KIND_ENV`]) and of `known` (kind [`KIND_KNOWN`]). Literals shorter
    /// than [`MIN_KNOWN_LEN`] are ignored.
    pub fn new<'a>(env_values: impl IntoIterator<Item = &'a str>, known: impl IntoIterator<Item = &'a str>) -> Self {
        Self { env: alternation(env_values), known: alternation(known) }
    }

    /// Every credential in `text`. Overlapping ranges are merged into one
    /// hit with the kinds of all of them.
    pub fn find(&self, text: &str, class: TextClass) -> Vec<Hit> {
        let mut raw: Vec<(&'static str, Range<usize>)> = crate::secret_filter::credential_spans(text);
        for (re, kind) in [(&self.env, KIND_ENV), (&self.known, KIND_KNOWN)] {
            if let Some(re) = re {
                raw.extend(re.find_iter(text).map(|m| (kind, m.range())));
            }
        }
        match class {
            TextClass::Prose => {
                for r in crate::vault::exclude::credential_value_spans(text) {
                    if !crate::secret_filter::is_reference(&text[r.clone()]) {
                        raw.push((KIND_LABELED, r));
                    }
                }
            }
            TextClass::Vault => {
                raw.extend(crate::vault::exclude::credential_value_spans(text).into_iter().map(|r| (KIND_LABELED, r)));
            }
            TextClass::Tool => {}
        }
        raw.extend(recovery_code_spans(text).into_iter().map(|r| (KIND_RECOVERY, r)));
        merge(raw)
    }
}

/// Merge overlapping ranges; each merged hit keeps every kind.
fn merge(mut raw: Vec<(&'static str, Range<usize>)>) -> Vec<Hit> {
    raw.retain(|(_, r)| !r.is_empty());
    raw.sort_by_key(|(_, r)| (r.start, std::cmp::Reverse(r.end)));
    let mut out: Vec<Hit> = Vec::new();
    for (kind, r) in raw {
        if let Some(last) = out.last_mut() {
            if r.start < last.range.end {
                last.range.end = last.range.end.max(r.end);
                if !last.kinds.contains(&kind) {
                    last.kinds.push(kind);
                    last.kinds.sort();
                }
                continue;
            }
        }
        out.push(Hit { kinds: vec![kind], range: r });
    }
    out
}

fn recovery_label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:recovery|backup|2fa|mfa|two[- ]factor|emergency|scratch)[ _-]*(?:codes?|keys?)\b|\bc[óo]digos?\s+de\s+(?:recupera[çc][ãa]o|backup|seguran[çc]a|emerg[êe]ncia)",
        )
        .unwrap()
    })
}

fn code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b[A-Za-z0-9]{4,12}(?:-[A-Za-z0-9]{4,12}){0,4}\b").unwrap())
}

/// A code: at least 8 letters and digits, with at least one digit.
fn is_code(s: &str) -> bool {
    let alnum = s.chars().filter(|c| c.is_ascii_alphanumeric()).count();
    alnum >= 8 && s.chars().any(|c| c.is_ascii_digit())
}

/// Recovery and backup codes: after a recovery-code label, the codes on the
/// rest of its line and on the following lines, up to the first non-empty
/// line without a code (at most 24 lines).
pub fn recovery_code_spans(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    for m in recovery_label_re().find_iter(text) {
        let mut pos = m.end();
        let mut found_any = false;
        for _ in 0..25 {
            if pos > text.len() {
                break;
            }
            let end = text[pos..].find('\n').map(|k| pos + k).unwrap_or(text.len());
            let line = &text[pos..end];
            let codes: Vec<Range<usize>> = code_re()
                .find_iter(line)
                .filter(|c| is_code(c.as_str()))
                .map(|c| pos + c.start()..pos + c.end())
                .collect();
            let blank = line.trim().is_empty();
            if codes.is_empty() && !blank && (found_any || pos != m.end()) {
                break;
            }
            if codes.is_empty() && blank && found_any {
                break;
            }
            found_any |= !codes.is_empty();
            out.extend(codes);
            if end >= text.len() {
                break;
            }
            pos = end + 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds_and_values(d: &Detector, text: &str, class: TextClass) -> Vec<(Vec<&'static str>, String)> {
        d.find(text, class).into_iter().map(|h| (h.kinds, text[h.range].to_string())).collect()
    }

    // Synthetic values are built at run time so no committed file holds a
    // contiguous credential-shaped string.
    fn gh() -> String {
        format!("ghp_{}", "A1b2C3d4E5".repeat(4))
    }

    #[test]
    fn shapes_env_and_labels() {
        let env = format!("tok-{}", "q".repeat(12));
        let d = Detector::new([env.as_str()], []);
        let text = format!("see {} and {env}\nsenha do roteador: Rt7-casa-99\nnothing: here", gh());
        let got = kinds_and_values(&d, &text, TextClass::Prose);
        assert_eq!(got.len(), 3, "{got:?}");
        assert_eq!(got[0].1, gh());
        assert!(got[0].0.contains(&"credential-github"));
        assert_eq!(got[1], (vec![KIND_ENV], env.clone()));
        assert_eq!(got[2], (vec![KIND_LABELED], "Rt7-casa-99".to_string()));
    }

    #[test]
    fn tool_text_skips_the_label_rule() {
        let d = Detector::default();
        let code = "struct Login { password: String }\nsenha: Rt7-casa-99";
        assert!(d.find(code, TextClass::Tool).is_empty());
        assert_eq!(d.find(code, TextClass::Prose).len(), 2);
    }

    #[test]
    fn prose_skips_references() {
        let d = Detector::default();
        assert!(d.find("password: $NUCLEUS_NTFY_TOKEN", TextClass::Prose).is_empty());
        assert!(d.find("password: Vaultwarden", TextClass::Prose).is_empty());
    }

    #[test]
    fn known_values_are_found_anywhere() {
        let d = Detector::new([], ["Rt7-casa-99"]);
        let got = kinds_and_values(&d, "cat note → Rt7-casa-99 (from the file)", TextClass::Tool);
        assert_eq!(got, vec![(vec![KIND_KNOWN], "Rt7-casa-99".to_string())]);
    }

    #[test]
    fn recovery_codes() {
        let text = "GitHub recovery codes:\n- 4f2a9-c81d0\n- 77b1e-0a3f9\n\nUnrelated line 2024-11-11";
        let got: Vec<&str> = recovery_code_spans(text).into_iter().map(|r| &text[r]).collect();
        assert_eq!(got, vec!["4f2a9-c81d0", "77b1e-0a3f9"]);
        let inline = "códigos de recuperação: 1234abcd 5678efgh";
        let got: Vec<&str> = recovery_code_spans(inline).into_iter().map(|r| &inline[r]).collect();
        assert_eq!(got, vec!["1234abcd", "5678efgh"]);
        assert!(recovery_code_spans("we talked about backup codes in general").is_empty());
    }

    #[test]
    fn overlapping_rules_merge() {
        let text = format!("token={}", gh());
        let hits = Detector::default().find(&text, TextClass::Prose);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(&text[hits[0].range.clone()], gh());
        assert!(hits[0].kinds.len() >= 2, "{hits:?}");
    }
}
