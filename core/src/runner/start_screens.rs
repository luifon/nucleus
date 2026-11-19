//! The screens Claude Code can show before its input prompt, in one table
//! (ADR-049 package "runner"). The TypeScript bot has the same table in
//! `messaging/whatsapp/src/start_screens.ts`; the shared fixtures are in
//! `core/testdata/start_screens.json`.
//!
//! Every marker is text of the screen itself: taken from screens seen on
//! real machines (the evidence of the test-instance runs, the existing
//! tests) or from the string table of the installed Claude Code binary
//! (2.1.327). No marker is invented. A screen not in the table that keeps
//! the prompt from showing fails the start after the readiness timeout with
//! [`super::StartError::NotReady`], which carries the first lines of the
//! screen.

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
}

/// How a marker is matched.
#[derive(Debug, Clone, Copy)]
pub enum Marker {
    /// Anywhere on the screen (the trust and resume rules before the table).
    Anywhere(&'static str),
    /// A screen line that starts with the text, after the line's leading
    /// spaces and box or status glyphs. A conversation shown again on
    /// `--resume` that quotes the text inside a sentence does not match.
    LineStart(&'static str),
    /// A screen line that starts with the first text and contains the second.
    LineStartWith(&'static str, &'static str),
}

pub struct StartScreen {
    pub id: ScreenId,
    pub marker: Marker,
    pub action: ScreenAction,
    /// Where the marker text comes from.
    pub source: &'static str,
}

/// The table, in the order it is checked: the screens that fail first, so
/// a screen that also shows an input row never counts as ready.
pub const START_SCREENS: &[StartScreen] = &[
    StartScreen {
        id: ScreenId::NotLoggedIn,
        marker: Marker::LineStartWith("Not logged in", "Please run /login"),
        action: ScreenAction::Fail,
        source: "seen on a macOS session without USER; also the binary's string table",
    },
    StartScreen {
        id: ScreenId::LoginPicker,
        marker: Marker::LineStart("Select login method:"),
        action: ScreenAction::Fail,
        source: "Claude Code 2.1.327 string table (login screen)",
    },
    StartScreen {
        id: ScreenId::AddedFolderConfirmation,
        marker: Marker::LineStart("Adding a new directory:"),
        action: ScreenAction::Fail,
        source: "Claude Code 2.1.327 string table (AddedFolderTrustPrompt: \"Yes, add it\" / \"No, leave it out\")",
    },
    StartScreen {
        id: ScreenId::FolderTrust,
        marker: Marker::Anywhere("trust this folder"),
        action: ScreenAction::AnswerTrust,
        source: "existing rule and tests",
    },
    StartScreen {
        id: ScreenId::ResumeFromSummary,
        marker: Marker::Anywhere("Resume from summary"),
        action: ScreenAction::AnswerResumeFromSummary,
        source: "existing rule and tests",
    },
    StartScreen {
        id: ScreenId::AutoModeNotice,
        marker: Marker::Anywhere("Auto mode lets Claude handle permission prompts automatically"),
        action: ScreenAction::WaitOut,
        source: "test-instance evidence, fourth run (transcript notice); Claude Code 2.1.327 appends it as a notice \
                 message 800 ms after the start and records hasSeenAutoModeEntryWarning",
    },
];

/// A screen line without its leading spaces and non-text glyphs (box
/// drawing, `⎿`, `✗`, `·`, `>`).
fn line_body(line: &str) -> &str {
    line.trim_start_matches(|c: char| !c.is_alphanumeric())
}

impl Marker {
    pub fn matches(&self, screen: &str) -> bool {
        match *self {
            Marker::Anywhere(t) => screen.contains(t),
            Marker::LineStart(t) => screen.lines().any(|l| line_body(l).starts_with(t)),
            Marker::LineStartWith(a, b) => screen.lines().any(|l| line_body(l).starts_with(a) && l.contains(b)),
        }
    }
}

/// The first screen of the table that `screen` shows.
pub fn classify(screen: &str) -> Option<&'static StartScreen> {
    START_SCREENS.iter().find(|s| s.marker.matches(screen))
}

/// The named error when `screen` shows a screen whose action is to fail.
pub fn failing(screen: &str) -> Option<StartError> {
    START_SCREENS.iter().filter(|s| s.action == ScreenAction::Fail).find(|s| s.marker.matches(screen)).map(|s| match s.id {
        ScreenId::NotLoggedIn => StartError::NotLoggedIn,
        ScreenId::LoginPicker => StartError::LoginPicker,
        ScreenId::AddedFolderConfirmation => StartError::AddedFolderConfirmation,
        // Not failing screens; the filter above keeps them out.
        ScreenId::FolderTrust | ScreenId::ResumeFromSummary | ScreenId::AutoModeNotice => unreachable!(),
    })
}

/// True when the screen shows the one-time auto-mode notice.
pub fn shows_auto_mode_notice(screen: &str) -> bool {
    START_SCREENS.iter().any(|s| s.id == ScreenId::AutoModeNotice && s.marker.matches(screen))
}

/// The first non-empty lines of a screen, for [`StartError::NotReady`]:
/// at most `lines` lines and `chars` characters, joined with " | ".
pub fn first_lines(screen: &str, lines: usize, chars: usize) -> String {
    let joined = screen.lines().map(str::trim).filter(|l| !l.is_empty()).take(lines).collect::<Vec<_>>().join(" | ");
    if joined.chars().count() <= chars {
        joined
    } else {
        joined.chars().take(chars).collect()
    }
}

/// How many lines and characters of an unknown screen a failed start
/// reports.
pub const SCREEN_LINES: usize = 8;
pub const SCREEN_CHARS: usize = 600;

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
        expect: Option<String>,
    }

    fn id_name(id: ScreenId) -> &'static str {
        match id {
            ScreenId::NotLoggedIn => "not-logged-in",
            ScreenId::LoginPicker => "login-picker",
            ScreenId::AddedFolderConfirmation => "added-folder-confirmation",
            ScreenId::FolderTrust => "folder-trust",
            ScreenId::ResumeFromSummary => "resume-from-summary",
            ScreenId::AutoModeNotice => "auto-mode-notice",
        }
    }

    /// The shared fixtures (also read by the TypeScript test).
    #[test]
    fn every_fixture_screen_is_classified_as_recorded() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/start_screens.json");
        let fixtures: Vec<Fixture> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(fixtures.len() >= 9);
        for f in &fixtures {
            let got = classify(&f.screen).map(|s| id_name(s.id).to_string());
            assert_eq!(got, f.expect, "{}", f.name);
        }
    }

    #[test]
    fn failing_screens_map_to_their_named_errors() {
        assert_eq!(failing("  Not logged in · Please run /login"), Some(StartError::NotLoggedIn));
        assert_eq!(failing("Select login method:\n ❯ 1. Claude account with subscription"), Some(StartError::LoginPicker));
        assert_eq!(failing(" Adding a new directory:\n ❯ 1. Yes, add it\n   2. No, leave it out"), Some(StartError::AddedFolderConfirmation));
        assert_eq!(failing("❯ \n⏵⏵ auto mode on (shift+tab to cycle)"), None);
        assert_eq!(failing("Do you trust this folder?"), None);
    }

    #[test]
    fn a_resumed_conversation_that_quotes_a_failing_screen_is_not_that_screen() {
        let history = "● The fire failed: the pane said \"Not logged in · Please run /login\".\n\
                       ● Then it showed Select login method: in the window.\n❯ \n⏵⏵ auto mode on";
        assert_eq!(failing(history), None);
    }

    #[test]
    fn unknown_screens_report_their_first_lines() {
        let s = "\n  Choose the credential to use:\n  1. account-a\n\n  2. account-b\n";
        assert_eq!(first_lines(s, 8, 600), "Choose the credential to use: | 1. account-a | 2. account-b");
        assert_eq!(first_lines(s, 1, 600), "Choose the credential to use:");
        assert_eq!(first_lines(s, 8, 6), "Choose");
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
