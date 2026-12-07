//! Resolve deployment names from `NUCLEUS_LAUNCHD_PREFIX`. The install
//! scripts check the ownership and markers of their destinations.

/// The live instance's prefix.
pub const DEFAULT_PREFIX: &str = "dev.nucleus";

/// The pattern every non-default prefix must match, as text for the notes
/// and messages: a lower-case letter, then lower-case letters and digits,
/// in groups joined by single `.` or `-`, at most [`PREFIX_MAX`] characters.
pub const PREFIX_PATTERN: &str = "^[a-z][a-z0-9]*([.-][a-z0-9]+)*$";

/// The maximum deployment prefix length.
pub const PREFIX_MAX: usize = 24;

/// The operating system whose names are derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Macos,
}

impl Os {
    pub fn parse(s: &str) -> Option<Os> {
        match s.to_ascii_lowercase().as_str() {
            "linux" => Some(Os::Linux),
            "macos" | "darwin" => Some(Os::Macos),
            _ => None,
        }
    }

    pub fn this() -> Os {
        if cfg!(target_os = "macos") { Os::Macos } else { Os::Linux }
    }
}

/// Every machine-wide name an instance's install scripts create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Names {
    pub prefix: String,
    /// `nucleus` for the default prefix, else the prefix.
    pub name_base: String,
    /// `nucleus` for the default prefix, else the prefix with `.` as `-`.
    pub unit_prefix: String,

}

impl Names {
    /// `KEY=value` lines for the scripts. Every value comes from a prefix
    /// that matched [`PREFIX_PATTERN`] or from fixed text, so it holds only
    /// letters, digits, `.`, `-`, `_` and `/`.
    pub fn shell_lines(&self) -> String {
        let rows = [
            ("KIND", "live"),
            ("PREFIX", &self.prefix),
            ("NAME_BASE", &self.name_base),
            ("UNIT_PREFIX", &self.unit_prefix),
        ];
        rows.iter().map(|(k, v)| format!("{k}={v}\n")).collect()
    }
}

fn is_default(prefix: Option<&str>) -> bool {
    prefix.is_none_or(|p| p == DEFAULT_PREFIX)
}

/// The names of `prefix`. The default prefix (or none) gives the
/// live names, unchanged from before. Call [`pattern_problem`] first for
/// any other prefix.
pub fn names_for(prefix: Option<&str>, _os: Os) -> Names {
    let default = is_default(prefix);
    let prefix = prefix.unwrap_or(DEFAULT_PREFIX).to_string();
    let base = if default { "nucleus".to_string() } else { prefix.clone() };
    let unit = if default { "nucleus".to_string() } else { prefix.replace('.', "-") };
    Names { prefix, name_base: base, unit_prefix: unit }
}

/// Why a non-default `prefix` cannot be used at all (any instance): it
/// does not match [`PREFIX_PATTERN`] or is longer than [`PREFIX_MAX`].
pub fn pattern_problem(prefix: &str) -> Option<String> {
    let bytes = prefix.as_bytes();
    let ok_chars = !bytes.is_empty()
        && bytes[0].is_ascii_lowercase()
        && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'.' || *b == b'-')
        && !bytes.windows(2).any(|w| matches!(w[0], b'.' | b'-') && matches!(w[1], b'.' | b'-'))
        && !matches!(bytes[bytes.len() - 1], b'.' | b'-');
    if !ok_chars {
        return Some(format!(
            "NUCLEUS_LAUNCHD_PREFIX = {prefix:?} does not match {PREFIX_PATTERN} (a lower-case letter, then lower-case \
             letters and digits in groups joined by one `.` or `-`)"
        ));
    }
    if prefix.len() > PREFIX_MAX {
        return Some(format!("NUCLEUS_LAUNCHD_PREFIX = {prefix} is longer than {PREFIX_MAX} characters"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_names_are_the_live_names() {
        let l = names_for(None, Os::Linux);
        assert_eq!(l, names_for(Some(DEFAULT_PREFIX), Os::Linux));
        assert_eq!(l, names_for(None, Os::Macos));
        assert_eq!(l.shell_lines().lines().count(), 4);
    }

    #[test]
    fn non_default_prefixes_must_match_the_pattern() {
        for bad in ["", "Test.copy", "../escape", "-x", "a b", "a..b", "a-", "1abc", "abcdefghijklmnopqrstuvwxyz"] {
            assert!(pattern_problem(bad).is_some(), "{bad:?} must be refused");
        }
        for good in ["custom.copy", "t1", "homelab-ci", "a.b-c"] {
            assert_eq!(pattern_problem(good), None, "{good}");
        }
    }
}
