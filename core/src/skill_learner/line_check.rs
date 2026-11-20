//! What an automatic change may not do (ADR-049 C10 fix round, finding
//! C10-3): change a skill's frontmatter, or add a line that Claude Code runs
//! or that changes what it loads. A closed check with named reasons; a line
//! it cannot classify makes the change wait for the operator too.
//!
//! The forms come from the vendor's documentation, read 2026-11-19:
//!
//! - code.claude.com/docs/en/skills, "Frontmatter reference": every field
//!   changes how or when a skill runs or what it may do. Among them `hooks`
//!   ("Hooks that Claude Code registers when the skill is invoked and keeps
//!   running for the rest of the session"), `allowed-tools` ("Tools Claude
//!   can use without asking permission during the turn that invokes this
//!   skill"), `model`, `effort`, `context`, `agent`, `shell`, `paths` ("Glob
//!   patterns that limit when this skill is activated"), `description` and
//!   `when_to_use` ("Claude uses this to decide when to apply the skill"),
//!   `disable-model-invocation`, `user-invocable`, `disallowed-tools`,
//!   `arguments`. "Claude Code ignores a field it doesn't recognize", and
//!   "reads the frontmatter only when the opening `---` is the file's first
//!   line". So no frontmatter key may be added, removed or changed by an
//!   automatic change, whatever its name.
//! - The same page, "Inject dynamic context": "The `` !`<command>` ``
//!   syntax runs shell commands before the skill content is sent to Claude"
//!   and "The inline form is only recognized when `!` appears at the start
//!   of a line or immediately after whitespace"; "For multi-line commands,
//!   use a fenced code block opened with ` ```! `".
//! - The same page, synced skills: Claude Code "attach[es] the files that
//!   `@` references name"; code.claude.com/docs/en/memory, "Import
//!   additional files": "CLAUDE.md files can import additional files using
//!   `@path/to/import` syntax" and "Import parsing skips Markdown code spans
//!   and fenced code blocks".
//!
//! The checks apply to the lines a change adds (a line already in the live
//! text was accepted by the operator).

/// Why an automatic change was refused by this check (closed list).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineRefusal {
    /// The draft's frontmatter adds, removes or changes `key`.
    Frontmatter(String),
    /// The frontmatter block of the draft or the live file cannot be read.
    FrontmatterUnreadable,
    /// An added line holds an inline command (`` !`cmd` ``).
    InlineCommand(usize),
    /// An added line opens a command block (` ```! `).
    CommandBlock(usize),
    /// An added line holds an `@path` reference outside code.
    Import(usize),
    /// An added line holds `!`, `@` or a fence in a form the check cannot
    /// classify (an unbalanced code span, a fence marker with text).
    Unclassified(usize),
}

impl LineRefusal {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Frontmatter(_) => "frontmatter-changed",
            Self::FrontmatterUnreadable => "frontmatter-unreadable",
            Self::InlineCommand(_) => "inline-command",
            Self::CommandBlock(_) => "command-block",
            Self::Import(_) => "import",
            Self::Unclassified(_) => "unclassified-line",
        }
    }
    pub fn text(&self) -> String {
        match self {
            Self::Frontmatter(k) => format!("frontmatter-changed: the change adds, removes or changes the frontmatter key `{k}`"),
            Self::FrontmatterUnreadable => "frontmatter-unreadable: the frontmatter cannot be read".into(),
            Self::InlineCommand(n) => format!("inline-command: added line {n} holds a !`command`"),
            Self::CommandBlock(n) => format!("command-block: added line {n} opens a ```! block"),
            Self::Import(n) => format!("import: added line {n} holds an @path reference"),
            Self::Unclassified(n) => format!("unclassified-line: added line {n} cannot be classified"),
        }
    }
}

/// The frontmatter block of a SKILL.md text: `None` when the first line is
/// not `---` (no frontmatter); `Some(Err)` when it opens but does not close.
fn frontmatter(text: &str) -> Option<Result<(&str, &str), ()>> {
    let t = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = t.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end() != "---" {
        return None;
    }
    let mut off = first.len();
    for l in lines {
        if l.trim_end() == "---" {
            return Some(Ok((&t[first.len()..off], &t[off + l.len()..])));
        }
        off += l.len();
    }
    Some(Err(()))
}

fn yaml_map(block: &str) -> Result<std::collections::BTreeMap<String, serde_yaml::Value>, ()> {
    if block.trim().is_empty() {
        return Ok(Default::default());
    }
    let v: serde_yaml::Value = serde_yaml::from_str(block).map_err(|_| ())?;
    match v {
        serde_yaml::Value::Mapping(m) => {
            let mut out = std::collections::BTreeMap::new();
            for (k, v) in m {
                let serde_yaml::Value::String(k) = k else { return Err(()) };
                out.insert(k, v);
            }
            Ok(out)
        }
        serde_yaml::Value::Null => Ok(Default::default()),
        _ => Err(()),
    }
}

/// The frontmatter keys whose difference between `live` and `draft` the
/// check refuses, ignoring `code_keys` (keys code sets on every accept).
/// A draft without the frontmatter block that the live file has (or the
/// reverse) cannot be read as a change of it.
fn frontmatter_refusals(live: &str, draft: &str, code_keys: &[&str]) -> Vec<LineRefusal> {
    let parse = |t: &str| match frontmatter(t) {
        None => Ok(None),
        Some(Ok((block, _))) => yaml_map(block).map(Some),
        Some(Err(())) => Err(()),
    };
    let (Ok(a), Ok(b)) = (parse(live), parse(draft)) else { return vec![LineRefusal::FrontmatterUnreadable] };
    let (a, b) = match (a, b) {
        (Some(a), Some(b)) => (a, b),
        (None, None) => return Vec::new(),
        _ => return vec![LineRefusal::FrontmatterUnreadable],
    };
    let mut keys: std::collections::BTreeSet<&String> = a.keys().collect();
    keys.extend(b.keys());
    keys.into_iter()
        .filter(|k| !code_keys.contains(&k.as_str()))
        .filter(|k| a.get(*k) != b.get(*k))
        .map(|k| LineRefusal::Frontmatter(k.clone()))
        .collect()
}

/// The body of a text (after a frontmatter block when there is one).
fn body(text: &str) -> &str {
    match frontmatter(text) {
        Some(Ok((_, b))) => b,
        _ => text,
    }
}

/// The text of `line` with its code spans removed; `None` when a backtick
/// run is not closed on the line.
fn without_code_spans(line: &str) -> Option<String> {
    let b = line.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'`' {
            let mut n = 0;
            while i + n < b.len() && b[i + n] == b'`' {
                n += 1;
            }
            let run = &line[i..i + n];
            let close = line[i + n..].find(run)?;
            i += n + close + n;
            out.push(' ');
            continue;
        }
        let c = line[i..].chars().next().unwrap_or(' ');
        out.push(c);
        i += c.len_utf8();
    }
    Some(out)
}

/// `!` followed by a backtick at the start of the line or after whitespace.
fn has_inline_command(line: &str) -> bool {
    let b = line.as_bytes();
    (0..b.len().saturating_sub(1)).any(|i| b[i] == b'!' && b[i + 1] == b'`' && (i == 0 || b[i - 1].is_ascii_whitespace()))
}

/// `@` followed by a non-space at the start or after whitespace.
fn has_import(text: &str) -> bool {
    let b = text.as_bytes();
    (0..b.len()).any(|i| b[i] == b'@' && (i == 0 || b[i - 1].is_ascii_whitespace()) && b.get(i + 1).is_some_and(|c| !c.is_ascii_whitespace()))
}

/// The fence marker of a line (three or more backticks or tildes after up
/// to three spaces) and the text after it.
fn fence(line: &str) -> Option<(char, usize, &str)> {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return None;
    }
    let c = t.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = t.chars().take_while(|x| *x == c).count();
    (n >= 3).then(|| (c, n, &t[n..]))
}

/// Refusals for the lines of `draft`'s body that are not lines of `live`'s
/// body (1-based line numbers within the draft's body).
fn added_line_refusals(live: &str, draft: &str) -> Vec<LineRefusal> {
    let mut have: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for l in body(live).lines() {
        *have.entry(l).or_default() += 1;
    }
    let mut out = Vec::new();
    let mut open: Option<(char, usize)> = None;
    for (i, l) in body(draft).lines().enumerate() {
        let n = i + 1;
        let added = match have.get_mut(l) {
            Some(c) if *c > 0 => {
                *c -= 1;
                false
            }
            _ => true,
        };
        if let Some((c, len)) = open {
            // Inside a fence: only its closing line matters.
            if let Some((c2, len2, rest)) = fence(l) {
                if c2 == c && len2 >= len && rest.trim().is_empty() {
                    open = None;
                }
            }
            continue;
        }
        if let Some((c, len, info)) = fence(l) {
            open = Some((c, len));
            if added {
                let info = info.trim_start();
                if info.starts_with('!') {
                    out.push(LineRefusal::CommandBlock(n));
                } else if info.contains('!') || info.contains('`') || info.contains('@') {
                    out.push(LineRefusal::Unclassified(n));
                }
            }
            continue;
        }
        if !added {
            continue;
        }
        if has_inline_command(l) {
            out.push(LineRefusal::InlineCommand(n));
            continue;
        }
        match without_code_spans(l) {
            Some(text) if has_import(&text) => out.push(LineRefusal::Import(n)),
            Some(_) => {}
            None if l.contains('!') || l.contains('@') => out.push(LineRefusal::Unclassified(n)),
            None => {}
        }
    }
    out
}

/// The keys code sets on a skill at accept (`suggestions::prepare_draft`):
/// a difference in them is code's, not the change's.
pub const SKILL_CODE_KEYS: &[&str] = &["name", "flavor", "created_by", "pinned"];

/// The check for an automatic patch of a skill: no frontmatter change (other
/// than [`SKILL_CODE_KEYS`]) and no added command or import line.
pub fn check_skill(live: &str, draft: &str) -> Vec<LineRefusal> {
    let mut out = frontmatter_refusals(live, draft, SKILL_CODE_KEYS);
    out.extend(added_line_refusals(live, draft));
    out
}

/// The check for an automatic knowledge change: knowledge files are plain
/// text, so a frontmatter block a draft adds is refused and the same line
/// checks apply.
pub fn check_knowledge(live: &str, draft: &str) -> Vec<LineRefusal> {
    let mut out = Vec::new();
    if frontmatter(draft).is_some() && frontmatter(live).is_none() {
        out.push(LineRefusal::Frontmatter("---".into()));
    }
    out.extend(added_line_refusals(live, draft));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = "---\nname: probe\ndescription: Does a probe\nflavor: recipe\n---\n# Probe\n\nRun it.\n\n# Failure modes\n- none\n";

    fn codes(v: &[LineRefusal]) -> Vec<&'static str> {
        v.iter().map(|r| r.code()).collect()
    }

    #[test]
    fn every_frontmatter_change_is_refused_except_the_code_set_keys() {
        for (draft, want) in [
            (LIVE.replace("flavor: recipe\n", "flavor: learned\ncreated_by: agent\n"), vec![]),
            (LIVE.replace("description: Does a probe", "description: Does a probe and more"), vec!["frontmatter-changed"]),
            (LIVE.replace("flavor: recipe\n", "flavor: recipe\nhooks:\n  PreToolUse:\n    - command: echo hi\n"), vec!["frontmatter-changed"]),
            (LIVE.replace("flavor: recipe\n", "flavor: recipe\nallowed-tools: Bash\n"), vec!["frontmatter-changed"]),
            (LIVE.replace("flavor: recipe\n", "flavor: recipe\npaths: \"**/*\"\n"), vec!["frontmatter-changed"]),
            (LIVE.replace("flavor: recipe\n", "flavor: recipe\nmodel: other\n"), vec!["frontmatter-changed"]),
            (LIVE.replace("flavor: recipe\n", "flavor: recipe\nsome-new-field: x\n"), vec!["frontmatter-changed"]),
            (LIVE.replace("description: Does a probe\n", ""), vec!["frontmatter-changed"]),
            (LIVE.replacen("---\n", "", 1), vec!["frontmatter-unreadable"]),
            (LIVE.replace("flavor: recipe\n", "flavor: [unclosed\n"), vec!["frontmatter-unreadable"]),
        ] {
            assert_eq!(codes(&check_skill(LIVE, &draft)), want, "{draft}");
        }
    }

    #[test]
    fn added_command_and_import_lines_are_refused_and_existing_ones_are_not() {
        let add = |line: &str| LIVE.replace("Run it.\n", &format!("Run it.\n{line}\n"));
        for (line, want) in [
            ("Then check the log.", vec![]),
            ("- status: !`git status`", vec!["inline-command"]),
            ("!`rm -rf x`", vec!["inline-command"]),
            ("KEY=!`cmd` stays text", vec![]),
            ("```!\nnode --version\n```", vec!["command-block"]),
            ("```  !\nls\n```", vec!["command-block"]),
            ("~~~!\nls\n~~~", vec!["command-block"]),
            ("```bash\n!`inside a fence`\n @notes\n```", vec![]),
            ("See @docs/notes first.", vec!["import"]),
            ("@~/.ssh/config", vec!["import"]),
            ("A ratio 3@5 is text.", vec![]),
            ("Write `@README` literally.", vec![]),
            ("An unbalanced ` span with @x", vec!["unclassified-line"]),
            ("```sh @x\nls\n```", vec!["unclassified-line"]),
        ] {
            assert_eq!(codes(&check_skill(LIVE, &add(line))), want, "{line}");
        }
        // A command line the operator accepted earlier is not an addition.
        let live = add("- status: !`git status`");
        assert!(check_skill(&live, &live.replace("Run it.", "Run it now.")).is_empty());
    }

    #[test]
    fn knowledge_lines_follow_the_same_checks() {
        assert!(check_knowledge("Use make.\n", "Use make.\nRun the tests first.\n").is_empty());
        assert_eq!(codes(&check_knowledge("", "See @AGENTS first.\n")), ["import"]);
        assert_eq!(codes(&check_knowledge("", "Run !`make` first.\n")), ["inline-command"]);
        assert_eq!(codes(&check_knowledge("", "---\npaths: x\n---\nfacts\n")), ["frontmatter-changed"]);
    }
}
