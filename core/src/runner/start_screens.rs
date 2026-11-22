//! The screens Claude Code can show before its input prompt, in one table
//! (ADR-049 package "runner"). The TypeScript bot has the same table in
//! `messaging/whatsapp/src/start_screens.ts`; both languages read the one
//! fixture file `core/testdata/start_screens.json` and must decide the same
//! for every screen in it.
//!
//! Every marker is text of the screen itself: taken from screens seen on
//! real machines (the evidence of the test-instance runs, the existing
//! tests) or from the string table of the installed Claude Code binary
//! (2.1.327). No marker is invented.
//!
//! A rule matches only where its screen appears, never anywhere in the
//! visible text: a resumed conversation shows earlier messages, and those
//! can quote any of these texts. Each rule is bound to the layout of its
//! screen ([`Rule`]): a status line below the input row, a dialog with its
//! option rows at the bottom of the screen, or the message directly above
//! the input row. A screen that shows a ready input prompt is ready, and no
//! dialog rule is evaluated on it; after a start has seen a ready input
//! prompt, no failure rule is evaluated again.
//!
//! A screen not in the table that keeps the prompt from showing fails the
//! start after the readiness timeout with [`super::StartError::NotReady`].
//! Its screen text goes only to the local log ([`screen_for_log`]), never
//! into the error.

use super::StartError;

/// What the session start does when a screen shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenAction {
    /// The folder trust screen: move the highlight to "Yes", press Enter
    /// once the highlight is visibly there (the behaviour before the table).
    AnswerTrust,
    /// The resume-from-summary picker: type `1` and Enter, at most twice
    /// (the behaviour before the table).
    AnswerResumeFromSummary,
    /// A one-time notice that takes no key: wait, bounded, until it has
    /// rendered and the screen is still, then type.
    WaitOut,
    /// "New MCP server found in this project": the code-owned answer is
    /// "Continue without using this MCP server". Enter only while that row
    /// is the highlighted row of the matched block (its default, captured
    /// from 2.1.330); otherwise Down (it is the last row), at most
    /// [`MCP_SCREEN_KEYS`] keys. Never a row that enables a server.
    AnswerMcpContinueWithout,
    /// Fail the start at once with the screen's named error.
    Fail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenId {
    NotLoggedIn,
    LoginPicker,
    AddedFolderConfirmation,
    FolderTrust,
    ResumeFromSummary,
    AutoModeNotice,
    ProjectMcpServer,
}

impl ScreenId {
    /// The name used in the shared fixtures and by the TypeScript table.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotLoggedIn => "not-logged-in",
            Self::LoginPicker => "login-picker",
            Self::AddedFolderConfirmation => "added-folder-confirmation",
            Self::FolderTrust => "folder-trust",
            Self::ResumeFromSummary => "resume-from-summary",
            Self::AutoModeNotice => "auto-mode-notice",
            Self::ProjectMcpServer => "project-mcp-server",
        }
    }
}

/// How an option row of a dialog is matched (its text after the highlight
/// `❯` and the number).
#[derive(Debug, Clone, Copy)]
pub enum Row {
    Starts(&'static str),
    Contains(&'static str),
}

/// Where on the screen a rule matches.
#[derive(Debug, Clone, Copy)]
pub enum Rule {
    /// A status line below a complete input box (see [`Layout`]) that
    /// contains every text. Conversation lines are never below the input
    /// row, so a quoted line of a resumed conversation cannot match.
    FooterStatus(&'static [&'static str]),
    /// A dialog at the bottom of the screen: at least two consecutive option
    /// rows (`[❯] <n>. <text>`, or the unnumbered select of
    /// [`Layout::select_blocks`]), each [`Row`] matching one of them, one row
    /// highlighted with `❯` when `highlight`, and below the rows no input row
    /// and no conversation line. With a `heading`, the rows directly follow
    /// (blank lines between are allowed) a line that starts with the heading
    /// after spaces only. Only evaluated when the screen has no ready input
    /// prompt.
    Dialog { heading: Option<&'static str>, rows: &'static [Row], highlight: bool },
    /// The message directly above the input row (the last block of
    /// non-blank lines, joined with spaces) contains the text.
    AboveInput(&'static str),
}

#[derive(Debug)]
pub struct StartScreen {
    pub id: ScreenId,
    pub rule: Rule,
    pub action: ScreenAction,
    /// Where the marker text comes from.
    pub source: &'static str,
}

/// The table. [`assess`] checks the status rules first, then whether the
/// input prompt is ready, then the dialogs in this order.
pub const START_SCREENS: &[StartScreen] = &[
    StartScreen {
        id: ScreenId::NotLoggedIn,
        rule: Rule::FooterStatus(&["Not logged in", "Please run /login"]),
        action: ScreenAction::Fail,
        source: "seen on a macOS session without USER, below the input row; also the binary's string table",
    },
    StartScreen {
        id: ScreenId::LoginPicker,
        rule: Rule::Dialog {
            heading: Some("Select login method:"),
            rows: &[Row::Starts("Claude account with subscription"), Row::Starts("Anthropic Console account")],
            highlight: true,
        },
        action: ScreenAction::Fail,
        source: "Claude Code 2.1.327 string table (login screen)",
    },
    StartScreen {
        id: ScreenId::AddedFolderConfirmation,
        rule: Rule::Dialog {
            heading: Some("Adding a new directory:"),
            rows: &[Row::Starts("Yes, add it")],
            highlight: true,
        },
        action: ScreenAction::Fail,
        source: "Claude Code 2.1.327 string table (AddedFolderTrustPrompt: \"Yes, add it\"); the cancel row is \
                 \"No, exit\" or \"No, leave it out\" (2.1.330 source; captured 2026-11-22)",
    },
    StartScreen {
        id: ScreenId::FolderTrust,
        rule: Rule::Dialog { heading: None, rows: &[Row::Contains("trust this folder"), Row::Starts("No, exit")], highlight: true },
        action: ScreenAction::AnswerTrust,
        source: "existing rule and tests; string table 2.1.327 (\"Yes, I trust this folder\" / \"No, exit\")",
    },
    StartScreen {
        id: ScreenId::ProjectMcpServer,
        rule: Rule::Dialog {
            heading: Some("New MCP server found in this project"),
            rows: &[Row::Starts("Use this MCP server"), Row::Starts(MCP_CONTINUE_WITHOUT_ROW)],
            highlight: true,
        },
        action: ScreenAction::AnswerMcpContinueWithout,
        source: "Claude Code 2.1.330, captured 2026-11-22 from a real session in a folder with an .mcp.json (the \
                 default highlight is \"Continue without using this MCP server\")",
    },
    StartScreen {
        id: ScreenId::ResumeFromSummary,
        rule: Rule::Dialog { heading: None, rows: &[Row::Starts("Resume from summary")], highlight: false },
        action: ScreenAction::AnswerResumeFromSummary,
        source: "existing rule and tests; string table 2.1.327",
    },
    StartScreen {
        id: ScreenId::AutoModeNotice,
        rule: Rule::AboveInput("Auto mode lets Claude handle permission prompts automatically"),
        action: ScreenAction::WaitOut,
        source: "test-instance evidence, fourth run (transcript notice); Claude Code 2.1.327 appends it as a notice \
                 message 800 ms after the start and records hasSeenAutoModeEntryWarning",
    },
];

/// The first characters of a conversation line: the message bullets, the
/// echoed input caret, and quote marks. None of them starts a status line.
const CONVERSATION_GLYPHS: &[char] = &['●', '⏺', '⎿', '❯', '>', '"', '“', '\''];

fn is_conversation_line(line: &str) -> bool {
    line.trim_start().starts_with(CONVERSATION_GLYPHS)
}

fn is_blank(line: &str) -> bool {
    line.trim().is_empty()
}

/// A line of only box-drawing rule characters (the input box's borders).
fn is_rule_line(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && t.chars().all(|c| matches!(c, '─' | '━' | '═' | '╌' | '-'))
}

/// An option row `[❯] <digits>. <text>`: whether it is highlighted, and
/// its text.
fn option_row(line: &str) -> Option<(bool, &str)> {
    let t = line.trim_start();
    let (highlighted, rest) = match t.strip_prefix('❯') {
        Some(r) => (true, r.trim_start()),
        None => (false, t),
    };
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 {
        return None;
    }
    let after = rest[digits..].strip_prefix('.')?;
    if !after.starts_with(char::is_whitespace) {
        return None;
    }
    Some((highlighted, after.trim()))
}

/// The input row: a line that starts with `❯` and is not an option row.
fn is_input_row(line: &str) -> bool {
    line.trim_start().starts_with('❯') && option_row(line).is_none()
}

/// The parts of a screen the rules are bound to.
pub struct Layout<'a> {
    lines: Vec<&'a str>,
    /// The last input row; Claude Code keeps its input box at the bottom.
    input_row: Option<usize>,
    /// An input row whose footer (the lines below it) holds no conversation
    /// line, with a ready marker: "Try " in the input row (the placeholder)
    /// or "auto mode" in the footer (the mode line).
    complete_box: bool,
}

impl<'a> Layout<'a> {
    pub fn of(screen: &'a str) -> Self {
        let lines: Vec<&str> = screen.lines().collect();
        let input_row = lines.iter().rposition(|l| is_input_row(l));
        let complete_box = input_row.is_some_and(|i| {
            let footer = &lines[i + 1..];
            footer.iter().all(|l| is_blank(l) || !is_conversation_line(l))
                && (lines[i].contains("Try ") || footer.iter().any(|l| l.contains("auto mode")))
        });
        Self { lines, input_row, complete_box }
    }

    fn footer(&self) -> &[&'a str] {
        match self.input_row {
            Some(i) => &self.lines[i + 1..],
            None => &[],
        }
    }

    fn matches(&self, rule: &Rule) -> bool {
        match *rule {
            Rule::FooterStatus(texts) => {
                self.complete_box && self.footer().iter().any(|l| texts.iter().all(|t| l.contains(t)))
            }
            Rule::Dialog { .. } => self.dialog_block(rule).is_some(),
            Rule::AboveInput(text) => {
                let Some(i) = self.input_row else { return false };
                let mut k = i;
                while k > 0 && (is_blank(self.lines[k - 1]) || is_rule_line(self.lines[k - 1])) {
                    k -= 1;
                }
                let end = k;
                while k > 0 && !is_blank(self.lines[k - 1]) && !is_rule_line(self.lines[k - 1]) {
                    k -= 1;
                }
                let message = self.lines[k..end].iter().map(|l| l.trim()).collect::<Vec<_>>().join(" ");
                message.contains(text)
            }
        }
    }

    /// The option rows `(highlighted, text)` of the block a dialog rule
    /// matches; `None` for another rule or no match.
    fn dialog_block(&self, rule: &Rule) -> Option<Vec<(bool, &'a str)>> {
        let Rule::Dialog { heading, rows, highlight } = *rule else { return None };
        self.dialog_blocks(heading).into_iter().find_map(|(end, block)| {
            (block.len() >= 2
                && rows.iter().all(|r| {
                    block.iter().any(|(_, text)| match *r {
                        Row::Starts(t) => text.starts_with(t),
                        Row::Contains(t) => text.contains(t),
                    })
                })
                && (!highlight || block.iter().any(|(h, _)| *h))
                && self.lines[end..].iter().all(|l| is_blank(l) || !(is_input_row(l) || is_conversation_line(l))))
            .then_some(block)
        })
    }

    /// The candidate blocks of option rows of a dialog, each as the index
    /// after its last row and its rows `(highlighted, text)`: runs of
    /// numbered option rows (with a heading, the run after each heading
    /// line), and the unnumbered selects of [`Layout::select_blocks`] (with a
    /// heading, those with a heading line above them).
    fn dialog_blocks(&self, heading: Option<&'static str>) -> Vec<(usize, Vec<(bool, &'a str)>)> {
        let n = self.lines.len();
        let run_at = |start: usize| {
            let mut end = start;
            while end < n && option_row(self.lines[end]).is_some() {
                end += 1;
            }
            (end, self.lines[start..end].iter().filter_map(|l| option_row(l)).collect::<Vec<_>>())
        };
        let mut out: Vec<(usize, Vec<(bool, &'a str)>)> = (0..n)
            .filter_map(|j| match heading {
                Some(h) => {
                    if !self.lines[j].trim_start().starts_with(h) {
                        return None;
                    }
                    let mut k = j + 1;
                    while k < n && is_blank(self.lines[k]) {
                        k += 1;
                    }
                    Some(run_at(k))
                }
                None => {
                    let starts_run = option_row(self.lines[j]).is_some() && (j == 0 || option_row(self.lines[j - 1]).is_none());
                    starts_run.then(|| run_at(j))
                }
            })
            .collect();
        for (start, end, rows) in self.select_blocks() {
            let headed = heading.is_none_or(|h| {
                self.lines[..start].iter().rev().take_while(|l| !is_input_row(l)).any(|l| l.trim_start().starts_with(h))
            });
            if headed {
                out.push((end, rows));
            }
        }
        out
    }

    /// The unnumbered selects on the screen, as `(start, end, rows)`. Claude
    /// Code 2.1.327 and 2.1.330 draw their folder dialogs this way (the
    /// select is rendered with hidden indexes and the cancel row first;
    /// captured from real sessions on the test instance, 2026-11-22):
    ///
    /// ```text
    ///  Security guide
    ///  ❯ No, exit
    ///    Yes, I trust this folder
    ///  Enter to confirm · Esc to cancel
    /// ```
    ///
    /// Each select ends at a footer line that starts with `Enter to confirm`
    /// (blank lines before it allowed). Its rows are the consecutive
    /// non-blank lines directly above it whose text starts in the column of
    /// the highlighted row: exactly one highlighted with `❯`, at least two
    /// rows, none numbered. The footer is the screen's own text; without it
    /// a block is not a select, so an echoed prompt with continuation lines
    /// is never one.
    fn select_blocks(&self) -> Vec<(usize, usize, Vec<(bool, &'a str)>)> {
        let mut out = Vec::new();
        for (f, footer) in self.lines.iter().enumerate() {
            // The footer is the screen's last non-blank line (review L2): an
            // echoed message quoting the rows and the footer has more
            // conversation below it.
            if !footer.trim_start().starts_with(SELECT_FOOTER) || self.lines[f + 1..].iter().any(|l| !is_blank(l)) {
                continue;
            }
            let mut end = f;
            while end > 0 && is_blank(self.lines[end - 1]) {
                end -= 1;
            }
            let row_of = |l: &'a str| -> Option<(bool, usize, &'a str)> {
                let lead = l.chars().take_while(|c| *c == ' ').count();
                let rest = &l[lead..];
                let (h, col, text) = match rest.strip_prefix('❯') {
                    Some(r) => {
                        let spaces = r.chars().take_while(|c| *c == ' ').count();
                        if spaces == 0 {
                            return None;
                        }
                        (true, lead + 1 + spaces, r[spaces..].trim_end())
                    }
                    None => (false, lead, rest.trim_end()),
                };
                (!text.is_empty() && option_row(text).is_none()).then_some((h, col, text))
            };
            let Some(col) = self.lines[..end].iter().rev().take_while(|l| !is_blank(l)).find_map(|l| row_of(l).filter(|r| r.0).map(|r| r.1)) else {
                continue;
            };
            let mut start = end;
            while start > 0 && row_of(self.lines[start - 1]).is_some_and(|r| r.1 == col) {
                start -= 1;
            }
            let rows: Vec<(bool, &str)> = self.lines[start..end].iter().filter_map(|l| row_of(l)).map(|(h, _, t)| (h, t)).collect();
            if rows.len() >= 2 && rows.iter().filter(|(h, _)| *h).count() == 1 {
                out.push((start, end, rows));
            }
        }
        out
    }
}

/// The first words of the footer line under an unnumbered select (Claude
/// Code 2.1.327, captured from a real session).
const SELECT_FOOTER: &str = "Enter to confirm";

/// What a start does with one captured screen.
#[derive(Debug, Clone, Copy)]
pub enum Assessment {
    /// A ready input prompt: the start can type.
    Ready,
    /// A screen of the table (never a [`ScreenAction::WaitOut`] one).
    Screen(&'static StartScreen),
    /// Neither: keep polling until the readiness timeout.
    Unknown,
}

impl Assessment {
    /// The name used in the shared fixtures: `ready`, a screen id, or
    /// `unknown`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Screen(s) => s.id.as_str(),
            Self::Unknown => "unknown",
        }
    }
}

/// Decide one captured screen: a status rule first (a status line below the
/// input row means the prompt is not usable), then a ready input prompt,
/// then the dialogs, which are never evaluated on a ready screen.
pub fn assess(screen: &str) -> Assessment {
    let layout = Layout::of(screen);
    let rules = START_SCREENS.iter().filter(|s| s.action != ScreenAction::WaitOut);
    if let Some(s) = rules.clone().find(|s| matches!(s.rule, Rule::FooterStatus(_)) && layout.matches(&s.rule)) {
        return Assessment::Screen(s);
    }
    if layout.complete_box {
        return Assessment::Ready;
    }
    match rules.clone().find(|s| matches!(s.rule, Rule::Dialog { .. }) && layout.matches(&s.rule)) {
        Some(s) => Assessment::Screen(s),
        None => Assessment::Unknown,
    }
}

/// The only row of the project MCP server screen a start may confirm.
pub const MCP_CONTINUE_WITHOUT_ROW: &str = "Continue without using this MCP server";

/// The most keys a start sends to the project MCP server screen.
pub const MCP_SCREEN_KEYS: u8 = 4;

/// The key for the project MCP server screen: Enter while the matched
/// block's highlighted row is exactly [`MCP_CONTINUE_WITHOUT_ROW`], Down
/// while it is another row (the answer is the last row), none otherwise.
pub fn mcp_screen_key(screen: &str) -> Option<&'static str> {
    match highlighted_row(screen, ScreenId::ProjectMcpServer)? {
        r if r == MCP_CONTINUE_WITHOUT_ROW => Some("Enter"),
        r if r.starts_with("Use this") => Some("Down"),
        _ => None,
    }
}

/// The row text that confirms the folder trust screen. Enter is sent only
/// while exactly this row is the highlighted row of the matched block.
pub const TRUST_YES_ROW: &str = "Yes, I trust this folder";

/// The highlighted row's text of the block the rule of screen `id` matches
/// on `screen` (review M2: the key is chosen from that block's own
/// highlighted row, never from the first `❯` line of the screen). `None`
/// when the screen is ready, or the rule matches no block.
pub fn highlighted_row(screen: &str, id: ScreenId) -> Option<String> {
    let layout = Layout::of(screen);
    if layout.complete_box {
        return None;
    }
    let s = START_SCREENS.iter().find(|s| s.id == id)?;
    let block = layout.dialog_block(&s.rule)?;
    let mut lit = block.iter().filter(|(h, _)| *h);
    let (_, text) = lit.next()?;
    lit.next().is_none().then(|| text.trim().to_string())
}

/// The heading line of the folder trust screen above the folder it names
/// (2.1.327 and 2.1.330, captured).
const TRUST_FOLDER_HEADING: &str = "Accessing workspace:";

/// The folder the folder trust screen names (review M2): the text after
/// [`TRUST_FOLDER_HEADING`] up to the next blank line or the "Quick safety
/// check" paragraph, wrapped lines joined without a separator (the pane
/// breaks a long path at its width), and a leading `~` expanded with
/// `home`. `None` when the screen names no folder.
pub fn trust_screen_folder(screen: &str, home: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    let lines: Vec<&str> = screen.lines().collect();
    let at = lines.iter().position(|l| l.trim_start().starts_with(TRUST_FOLDER_HEADING))?;
    let mut parts: Vec<&str> = Vec::new();
    let same_line = lines[at].trim_start()[TRUST_FOLDER_HEADING.len()..].trim();
    if !same_line.is_empty() {
        parts.push(same_line);
    }
    let mut k = at + 1;
    if parts.is_empty() {
        while k < lines.len() && is_blank(lines[k]) {
            k += 1;
        }
    }
    while k < lines.len() && !is_blank(lines[k]) && !lines[k].trim_start().starts_with("Quick safety check") {
        parts.push(lines[k].trim());
        k += 1;
    }
    let joined: String = parts.concat();
    if joined.is_empty() {
        return None;
    }
    match (joined.strip_prefix('~'), home) {
        (Some(rest), Some(h)) if rest.is_empty() || rest.starts_with('/') => Some(h.join(rest.trim_start_matches('/'))),
        (Some(_), _) => None,
        (None, _) => Some(std::path::PathBuf::from(joined)),
    }
}

/// The named error of a failing screen.
pub fn start_error_of(s: &StartScreen) -> Option<StartError> {
    match s.id {
        ScreenId::NotLoggedIn => Some(StartError::NotLoggedIn),
        ScreenId::LoginPicker => Some(StartError::LoginPicker),
        ScreenId::AddedFolderConfirmation => Some(StartError::AddedFolderConfirmation),
        ScreenId::FolderTrust | ScreenId::ResumeFromSummary | ScreenId::AutoModeNotice | ScreenId::ProjectMcpServer => None,
    }
}

/// The named error when [`assess`] finds a screen whose action is to fail.
pub fn failing(screen: &str) -> Option<StartError> {
    match assess(screen) {
        Assessment::Screen(s) if s.action == ScreenAction::Fail => start_error_of(s),
        _ => None,
    }
}

/// True when the message directly above the input row is the one-time
/// auto-mode notice.
pub fn shows_auto_mode_notice(screen: &str) -> bool {
    let layout = Layout::of(screen);
    START_SCREENS.iter().any(|s| s.id == ScreenId::AutoModeNotice && layout.matches(&s.rule))
}

/// The first non-empty lines of a screen: at most `lines` lines and `chars`
/// characters, joined with " | ".
pub fn first_lines(screen: &str, lines: usize, chars: usize) -> String {
    let joined = screen.lines().map(str::trim).filter(|l| !l.is_empty()).take(lines).collect::<Vec<_>>().join(" | ");
    if joined.chars().count() <= chars {
        joined
    } else {
        joined.chars().take(chars).collect()
    }
}

/// How many lines and characters of an unknown screen go to the log.
pub const SCREEN_LINES: usize = 8;
pub const SCREEN_CHARS: usize = 600;

/// The screen of a failed start for the local log only: redacted with the
/// repository's log redaction (credential shapes and URL queries,
/// [`crate::broker::service::redact_for_log`]; identifiers and home folders,
/// [`crate::diary::redact`]) before it is cut to [`SCREEN_LINES`] lines and
/// [`SCREEN_CHARS`] characters. Never put it in an error, a database row or
/// a message.
pub fn screen_for_log(screen: &str) -> String {
    let redacted = crate::diary::redact(&crate::broker::service::redact_for_log(screen));
    first_lines(&redacted, SCREEN_LINES, SCREEN_CHARS)
}

/// Whether this start can show the one-time auto-mode notice: the session
/// runs in auto mode (or in Claude Code's default mode, which is auto in
/// current versions), and the configuration folder's `.claude.json`
/// (`claude_json`, `None` when it cannot be read) does not record
/// `hasSeenAutoModeEntryWarning: true`. Read only; nothing is written.
pub fn auto_mode_notice_possible(permission_mode: Option<crate::claude::PermissionMode>, claude_json: Option<&str>) -> bool {
    if !matches!(permission_mode, None | Some(crate::claude::PermissionMode::Auto)) {
        return false;
    }
    let seen = claude_json
        .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
        .and_then(|v| v.get("hasSeenAutoModeEntryWarning").and_then(|b| b.as_bool()))
        .unwrap_or(false);
    !seen
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::PermissionMode;

    #[derive(serde::Deserialize)]
    struct Fixture {
        name: String,
        screen: String,
        expect: String,
        notice: bool,
    }

    fn fixtures() -> Vec<Fixture> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/start_screens.json");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// The shared fixtures (the TypeScript test reads the same file and
    /// asserts the same decisions).
    #[test]
    fn every_fixture_screen_is_decided_as_recorded() {
        let fixtures = fixtures();
        assert!(fixtures.len() >= 20);
        for f in &fixtures {
            assert_eq!(assess(&f.screen).name(), f.expect, "{}", f.name);
            assert_eq!(shows_auto_mode_notice(&f.screen), f.notice, "{} (notice)", f.name);
        }
        // Every screen of the table, ready and unknown have a fixture.
        for s in START_SCREENS.iter().filter(|s| s.action != ScreenAction::WaitOut) {
            assert!(fixtures.iter().any(|f| f.expect == s.id.as_str()), "{}", s.id.as_str());
        }
        assert!(fixtures.iter().any(|f| f.notice));
    }

    /// Review R1: each marker text inside conversation content of a resumed
    /// session, beside a ready input prompt, is a ready screen, never a
    /// failing one.
    #[test]
    fn conversation_text_with_a_marker_is_never_a_failing_screen() {
        let ready = "\n\n❯ \n~/work/project | main | Opus 4.8\n⏵⏵ auto mode on (shift+tab to cycle)";
        for line in [
            "● Not logged in · Please run /login",
            "❯ Not logged in · Please run /login",
            "  \"Not logged in · Please run /login\"",
            "● Select login method:",
            "❯ Select login method:",
            "❯ Adding a new directory: /some/project",
            "● Adding a new directory:",
        ] {
            let screen = format!("● Earlier answer.\n{line}{ready}");
            assert_eq!(assess(&screen).name(), "ready", "{line}");
            assert_eq!(failing(&screen), None, "{line}");
        }
    }

    /// Review L1 and the coordinator's ruling: the project MCP server
    /// screen (captured) is answered only with "Continue without using this
    /// MCP server"; a highlight on a row that would use a server gets Down,
    /// never Enter.
    #[test]
    fn the_project_mcp_screen_is_answered_only_with_continue_without() {
        let captured = fixtures().into_iter().find(|f| f.expect == "project-mcp-server").unwrap().screen;
        assert_eq!(highlighted_row(&captured, ScreenId::ProjectMcpServer).as_deref(), Some(MCP_CONTINUE_WITHOUT_ROW));
        assert_eq!(mcp_screen_key(&captured), Some("Enter"));
        let on_use = captured
            .replace("    Use this MCP server", "  ❯ Use this MCP server")
            .replace("  ❯ Continue without", "    Continue without");
        assert_eq!(assess(&on_use).name(), "project-mcp-server");
        assert_eq!(mcp_screen_key(&on_use), Some("Down"));
        let on_all = captured
            .replace("    Use this and all future", "  ❯ Use this and all future")
            .replace("  ❯ Continue without", "    Continue without");
        assert_eq!(mcp_screen_key(&on_all), Some("Down"));
        assert_eq!(mcp_screen_key("❯ \n⏵⏵ auto mode on (shift+tab to cycle)"), None, "a ready screen");
    }

    /// Review M2: the folder the trust screen names, wrapped lines joined,
    /// `~` expanded.
    #[test]
    fn the_trust_screen_names_its_folder() {
        let captured = fixtures().into_iter().find(|f| f.name.starts_with("folder trust screen of 2.1.330")).unwrap().screen;
        assert_eq!(trust_screen_folder(&captured, None), Some(std::path::PathBuf::from("/w/acme__widget/item-6")));
        let wrapped = " Accessing workspace:\n\n /home/someone/nucleus-work/acme__widget/run-12-item-3/a-very-long-na\n me\n\n Quick safety check: x";
        assert_eq!(trust_screen_folder(wrapped, None), Some(std::path::PathBuf::from("/home/someone/nucleus-work/acme__widget/run-12-item-3/a-very-long-name")));
        let tilde = " Accessing workspace:\n\n ~/w/acme__widget/item-6\n Quick safety check: x";
        assert_eq!(trust_screen_folder(tilde, Some(std::path::Path::new("/h"))), Some(std::path::PathBuf::from("/h/w/acme__widget/item-6")));
        assert_eq!(trust_screen_folder(tilde, None), None);
        assert_eq!(trust_screen_folder(" Security guide\n ❯ No, exit", None), None);
    }

    #[test]
    fn failing_screens_map_to_their_named_errors() {
        assert_eq!(failing("❯ \n  Not logged in · Please run /login\n⏵⏵ auto mode on (shift+tab to cycle)"), Some(StartError::NotLoggedIn));
        assert_eq!(
            failing(" Select login method:\n\n ❯ 1. Claude account with subscription\n   2. Anthropic Console account"),
            Some(StartError::LoginPicker)
        );
        assert_eq!(failing(" Adding a new directory:\n ❯ 1. Yes, add it\n   2. No, leave it out"), Some(StartError::AddedFolderConfirmation));
        // A heading without its option rows is not the dialog.
        assert_eq!(failing(" Select login method:"), None);
        assert_eq!(failing(" Adding a new directory: /some/project"), None);
        assert_eq!(failing("❯ \n⏵⏵ auto mode on (shift+tab to cycle)"), None);
        assert_eq!(failing(" Do you trust this folder?\n ❯ 1. Yes, I trust this folder\n   2. No, exit"), None);
    }

    #[test]
    fn the_notice_counts_only_directly_above_the_input_row() {
        let n = "Auto mode lets Claude handle permission prompts automatically — Claude checks each tool call.";
        let wrapped = "Auto mode lets Claude handle permission\nprompts automatically — Claude checks each tool call.";
        let ready = "❯ \n⏵⏵ auto mode on (shift+tab to cycle)";
        assert!(shows_auto_mode_notice(&format!("{n}\n\n{ready}")));
        assert!(shows_auto_mode_notice(&format!("● Hello.\n\n{wrapped}\n\n─────\n{ready}")));
        assert!(!shows_auto_mode_notice(&format!("{n}\n\n● A later answer.\n\n{ready}")));
        assert!(!shows_auto_mode_notice(&format!("{ready}\n{n}")));
    }

    #[test]
    fn the_log_text_of_a_screen_is_redacted_and_bounded() {
        let s = "\n  Choose the credential to use:\n  1. someone@example.com\n\n  2. https://h.example/cb?code=SECRET_SENTINEL\n";
        let log = screen_for_log(s);
        assert!(log.starts_with("Choose the credential to use: | 1. <email> | 2. https://h.example/cb?…"), "{log}");
        assert!(!log.contains("SECRET_SENTINEL") && !log.contains("someone@"), "{log}");
        assert_eq!(first_lines(s, 1, 600), "Choose the credential to use:");
        assert_eq!(first_lines(s, 8, 6), "Choose");
        let long = "x".repeat(5000);
        assert_eq!(screen_for_log(&long).chars().count(), SCREEN_CHARS);
    }

    #[test]
    fn the_auto_mode_notice_is_awaited_only_when_it_can_still_show() {
        assert!(auto_mode_notice_possible(Some(PermissionMode::Auto), None));
        assert!(auto_mode_notice_possible(None, Some("{\"hasCompletedOnboarding\":true}")));
        assert!(auto_mode_notice_possible(Some(PermissionMode::Auto), Some("not json")));
        assert!(!auto_mode_notice_possible(Some(PermissionMode::Auto), Some("{\"hasSeenAutoModeEntryWarning\":true}")));
        assert!(auto_mode_notice_possible(Some(PermissionMode::Auto), Some("{\"hasSeenAutoModeEntryWarning\":false}")));
        assert!(!auto_mode_notice_possible(Some(PermissionMode::Default), None));
        assert!(!auto_mode_notice_possible(Some(PermissionMode::BypassPermissions), None));
    }
}
