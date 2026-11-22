// The screens Claude Code can show before its input prompt, in one table
// (ADR-049 package "runner"). Mirror of core/src/runner/start_screens.rs;
// both languages read the one fixture file core/testdata/start_screens.json
// and must decide the same for every screen in it.
//
// Every marker is text of the screen itself: from screens seen on real
// machines (the test-instance evidence, the existing tests) or from the
// string table of the installed Claude Code binary (2.1.327). No marker is
// invented.
//
// A rule matches only where its screen appears, never anywhere in the
// visible text: a resumed conversation shows earlier messages, and those can
// quote any of these texts. Each rule is bound to the layout of its screen
// (`Rule`): a status line below the input row, a dialog with its option rows
// at the bottom of the screen, or the message directly above the input row.
// A screen that shows a ready input prompt is ready, and no dialog rule is
// evaluated on it; after a start has seen a ready input prompt, no failure
// rule is evaluated again.
//
// A screen not in the table that keeps the prompt from showing fails the
// start after the readiness timeout with the "not-ready" error. Its screen
// text goes only to the local log (`screenForLog`), never into the error.

import { redact as redactIdentifiers } from "./diary.js";
import { redactCredentials } from "./secret_filter.js";

export type ScreenAction =
  | "answer-trust"
  | "answer-mcp-continue-without"
  | "answer-resume-from-summary"
  | "wait-out"
  | "fail";

export type ScreenId =
  | "not-logged-in"
  | "login-picker"
  | "added-folder-confirmation"
  | "folder-trust"
  | "resume-from-summary"
  | "auto-mode-notice"
  | "project-mcp-server";

/** How an option row of a dialog is matched (its text after the highlight
 *  `❯` and the number). */
export type Row = { starts: string } | { contains: string };

/** Where on the screen a rule matches. Mirror of core's `Rule`:
 *  - footerStatus: a status line below a complete input box that contains
 *    every text;
 *  - dialog: at least two consecutive option rows (`[❯] <n>. <text>`, or an
 *    unnumbered select, see `selectBlocks`), each
 *    row rule matching one, one highlighted when `highlight`, below them no
 *    input row and no conversation line; with a heading, the rows directly
 *    follow (blank lines allowed) a line that starts with it after spaces;
 *  - aboveInput: the message directly above the input row (its last block
 *    of non-blank lines, joined with spaces) contains the text. */
export type Rule =
  | { footerStatus: string[] }
  | { dialog: { heading: string | null; rows: Row[]; highlight: boolean } }
  | { aboveInput: string };

export interface StartScreen {
  id: ScreenId;
  rule: Rule;
  action: ScreenAction;
}

/** The table. `assess` checks the status rules first, then whether the input
 *  prompt is ready, then the dialogs in this order. */
export const START_SCREENS: readonly StartScreen[] = [
  { id: "not-logged-in", rule: { footerStatus: ["Not logged in", "Please run /login"] }, action: "fail" },
  {
    id: "login-picker",
    rule: {
      dialog: {
        heading: "Select login method:",
        rows: [{ starts: "Claude account with subscription" }, { starts: "Anthropic Console account" }],
        highlight: true,
      },
    },
    action: "fail",
  },
  {
    id: "added-folder-confirmation",
    rule: { dialog: { heading: "Adding a new directory:", rows: [{ starts: "Yes, add it" }], highlight: true } },
    action: "fail",
  },
  {
    id: "folder-trust",
    rule: { dialog: { heading: null, rows: [{ contains: "trust this folder" }, { starts: "No, exit" }], highlight: true } },
    action: "answer-trust",
  },
  {
    // Captured from Claude Code 2.1.330 (2026-11-22); the answer is the
    // continue-without row, its default highlight. Mirror of core's rule.
    id: "project-mcp-server",
    rule: {
      dialog: {
        heading: "New MCP server found in this project",
        rows: [{ starts: "Use this MCP server" }, { starts: "Continue without using this MCP server" }],
        highlight: true,
      },
    },
    action: "answer-mcp-continue-without",
  },
  {
    id: "resume-from-summary",
    rule: { dialog: { heading: null, rows: [{ starts: "Resume from summary" }], highlight: false } },
    action: "answer-resume-from-summary",
  },
  {
    id: "auto-mode-notice",
    rule: { aboveInput: "Auto mode lets Claude handle permission prompts automatically" },
    action: "wait-out",
  },
];

/** The first characters of a conversation line: message bullets, the echoed
 *  input caret, quote marks. None of them starts a status line. */
const CONVERSATION_GLYPHS = ["●", "⏺", "⎿", "❯", ">", '"', "“", "'"];

function isConversationLine(line: string): boolean {
  const t = line.trimStart();
  return CONVERSATION_GLYPHS.some((g) => t.startsWith(g));
}

function isBlank(line: string): boolean {
  return line.trim() === "";
}

function isRuleLine(line: string): boolean {
  const t = line.trim();
  return t !== "" && /^[─━═╌-]+$/u.test(t);
}

/** An option row `[❯] <digits>. <text>`: whether it is highlighted, and its
 *  text; null for any other line. */
function optionRow(line: string): { highlighted: boolean; text: string } | null {
  let t = line.trimStart();
  let highlighted = false;
  if (t.startsWith("❯")) {
    highlighted = true;
    t = t.slice("❯".length).trimStart();
  }
  const m = /^[0-9]+\.(\s.*|)$/su.exec(t);
  if (!m || m[1] === "") return null;
  return { highlighted, text: m[1].trim() };
}

function isInputRow(line: string): boolean {
  return line.trimStart().startsWith("❯") && optionRow(line) === null;
}

/** The parts of a screen the rules are bound to. Mirror of core's Layout. */
class Layout {
  readonly lines: string[];
  readonly inputRow: number | null;
  readonly completeBox: boolean;

  constructor(screen: string) {
    // Rust's str::lines: split on \n, drop one trailing empty line, strip \r.
    const lines = screen.split("\n").map((l) => (l.endsWith("\r") ? l.slice(0, -1) : l));
    if (lines.length > 0 && lines[lines.length - 1] === "") lines.pop();
    this.lines = lines;
    let input: number | null = null;
    for (let i = lines.length - 1; i >= 0; i--) {
      if (isInputRow(lines[i])) {
        input = i;
        break;
      }
    }
    this.inputRow = input;
    if (input === null) {
      this.completeBox = false;
    } else {
      const footer = lines.slice(input + 1);
      this.completeBox =
        footer.every((l) => isBlank(l) || !isConversationLine(l)) &&
        (lines[input].includes("Try ") || footer.some((l) => l.includes("auto mode")));
    }
  }

  footer(): string[] {
    return this.inputRow === null ? [] : this.lines.slice(this.inputRow + 1);
  }

  matches(rule: Rule): boolean {
    if ("footerStatus" in rule) {
      return this.completeBox && this.footer().some((l) => rule.footerStatus.every((t) => l.includes(t)));
    }
    if ("aboveInput" in rule) {
      if (this.inputRow === null) return false;
      let k = this.inputRow;
      while (k > 0 && (isBlank(this.lines[k - 1]) || isRuleLine(this.lines[k - 1]))) k--;
      const end = k;
      while (k > 0 && !isBlank(this.lines[k - 1]) && !isRuleLine(this.lines[k - 1])) k--;
      return this.lines
        .slice(k, end)
        .map((l) => l.trim())
        .join(" ")
        .includes(rule.aboveInput);
    }
    return this.dialogBlock(rule) !== null;
  }

  /** The rows of the block a dialog rule matches, or null. Mirror of core's
   *  `dialog_block`. */
  dialogBlock(rule: Rule): OptionRow[] | null {
    if (!("dialog" in rule)) return null;
    const { heading, rows, highlight } = rule.dialog;
    for (const [end, block] of this.dialogBlocks(heading)) {
      if (
        block.length >= 2 &&
        rows.every((r) => block.some((b) => ("starts" in r ? b.text.startsWith(r.starts) : b.text.includes(r.contains)))) &&
        (!highlight || block.some((b) => b.highlighted)) &&
        this.lines.slice(end).every((l) => isBlank(l) || !(isInputRow(l) || isConversationLine(l)))
      ) {
        return block;
      }
    }
    return null;
  }

  /** The candidate blocks of a dialog, each as the index after its last row
   *  and its rows: runs of numbered option rows (with a heading, the run
   *  after each heading line) and the unnumbered selects of `selectBlocks`
   *  (with a heading, those with a heading line above them). Mirror of
   *  core's `dialog_blocks`. */
  private dialogBlocks(heading: string | null): [number, OptionRow[]][] {
    const n = this.lines.length;
    const runAt = (start: number): [number, OptionRow[]] => {
      let end = start;
      while (end < n && optionRow(this.lines[end]) !== null) end++;
      return [end, this.lines.slice(start, end).map(optionRow).filter((r): r is OptionRow => r !== null)];
    };
    const out: [number, OptionRow[]][] = [];
    for (let j = 0; j < n; j++) {
      if (heading !== null) {
        if (!this.lines[j].trimStart().startsWith(heading)) continue;
        let k = j + 1;
        while (k < n && isBlank(this.lines[k])) k++;
        out.push(runAt(k));
      } else if (optionRow(this.lines[j]) !== null && (j === 0 || optionRow(this.lines[j - 1]) === null)) {
        out.push(runAt(j));
      }
    }
    for (const [start, end, rows] of this.selectBlocks()) {
      let headed = heading === null;
      for (let k = start - 1; k >= 0 && !headed; k--) {
        if (isInputRow(this.lines[k])) break;
        if (heading !== null && this.lines[k].trimStart().startsWith(heading)) headed = true;
      }
      if (headed) out.push([end, rows]);
    }
    return out;
  }

  /** The unnumbered selects on the screen, as [start, end, rows]: Claude Code
   *  2.1.327 and 2.1.330 draw their folder dialogs with hidden indexes and the
   *  cancel row first (captured from real sessions, 2026-11-22). Each ends at
   *  a footer line that starts with "Enter to confirm" (blank lines before it
   *  allowed); its rows are the consecutive non-blank lines directly above
   *  whose text starts in the column of the highlighted row: exactly one
   *  highlighted with `❯`, at least two, none numbered. Mirror of core's
   *  `select_blocks`. */
  private selectBlocks(): [number, number, OptionRow[]][] {
    const out: [number, number, OptionRow[]][] = [];
    const rowOf = (l: string): { highlighted: boolean; col: number; text: string } | null => {
      const lead = l.length - l.replace(/^ +/u, "").length;
      const rest = l.slice(lead);
      let highlighted = false;
      let col = lead;
      let text = rest.trimEnd();
      if (rest.startsWith("❯")) {
        const r = rest.slice("❯".length);
        const spaces = r.length - r.replace(/^ +/u, "").length;
        if (spaces === 0) return null;
        highlighted = true;
        col = lead + 1 + spaces;
        text = r.slice(spaces).trimEnd();
      }
      return text !== "" && optionRow(text) === null ? { highlighted, col, text } : null;
    };
    this.lines.forEach((footer, f) => {
      // The footer is the screen's last non-blank line (review L2).
      if (!footer.trimStart().startsWith(SELECT_FOOTER) || this.lines.slice(f + 1).some((l) => !isBlank(l))) return;
      let end = f;
      while (end > 0 && isBlank(this.lines[end - 1])) end--;
      let col: number | null = null;
      for (let k = end - 1; k >= 0 && !isBlank(this.lines[k]); k--) {
        const r = rowOf(this.lines[k]);
        if (r && r.highlighted) {
          col = r.col;
          break;
        }
      }
      if (col === null) return;
      let start = end;
      while (start > 0) {
        const r = rowOf(this.lines[start - 1]);
        if (!r || r.col !== col) break;
        start--;
      }
      const rows = this.lines
        .slice(start, end)
        .map(rowOf)
        .filter((r): r is { highlighted: boolean; col: number; text: string } => r !== null)
        .map((r) => ({ highlighted: r.highlighted, text: r.text }));
      if (rows.length >= 2 && rows.filter((r) => r.highlighted).length === 1) out.push([start, end, rows]);
    });
    return out;
  }
}

/** The first words of the footer line under an unnumbered select (Claude
 *  Code 2.1.327, captured from a real session). */
const SELECT_FOOTER = "Enter to confirm";

type OptionRow = { highlighted: boolean; text: string };

/** The most keys a start sends to the project MCP server screen. */
export const MCP_SCREEN_KEYS = 4;

/** The highlighted row's text of the block the rule of screen `id` matches,
 *  or null (a ready screen, no match). Mirror of core's `highlighted_row`. */
export function highlightedRow(screen: string, id: ScreenId): string | null {
  const layout = new Layout(screen);
  if (layout.completeBox) return null;
  const s = START_SCREENS.find((x) => x.id === id);
  const block = s ? layout.dialogBlock(s.rule) : null;
  const lit = block ? block.filter((b) => b.highlighted) : [];
  return lit.length === 1 ? lit[0].text.trim() : null;
}

/** The key for the project MCP server screen: Enter while the highlighted
 *  row is exactly the continue-without row, Down while it is a row that
 *  would use a server (the answer is the last row), else none. Mirror of
 *  core's `mcp_screen_key`. */
export function mcpScreenKey(screen: string): "Enter" | "Down" | null {
  const row = highlightedRow(screen, "project-mcp-server");
  if (row === "Continue without using this MCP server") return "Enter";
  if (row !== null && row.startsWith("Use this")) return "Down";
  return null;
}

/** What a start does with one captured screen. */
export type Assessment = { kind: "ready" } | { kind: "screen"; screen: StartScreen } | { kind: "unknown" };

/** The fixture name of an assessment: `ready`, a screen id, or `unknown`. */
export function assessmentName(a: Assessment): string {
  return a.kind === "screen" ? a.screen.id : a.kind;
}

/** Decide one captured screen: a status rule first, then a ready input
 *  prompt, then the dialogs, which are never evaluated on a ready screen.
 *  Mirror of core's `assess`. */
export function assess(screen: string): Assessment {
  const layout = new Layout(screen);
  const rules = START_SCREENS.filter((s) => s.action !== "wait-out");
  const status = rules.find((s) => "footerStatus" in s.rule && layout.matches(s.rule));
  if (status) return { kind: "screen", screen: status };
  if (layout.completeBox) return { kind: "ready" };
  const dialog = rules.find((s) => "dialog" in s.rule && layout.matches(s.rule));
  return dialog ? { kind: "screen", screen: dialog } : { kind: "unknown" };
}

/** The named reasons a session start fails (mirror of core's StartError). */
export type StartErrorName =
  | "not-logged-in"
  | "login-picker"
  | "added-folder-confirmation"
  | "folder-trust-not-allowed"
  | "resume-from-summary-stuck"
  | "not-ready";

/** Code-owned English text for the operator, per reason. `detail` is a
 *  number from code (answers, seconds), never screen text. */
export function startErrorText(name: StartErrorName, detail?: string): string {
  switch (name) {
    case "not-logged-in":
      return (
        "Claude Code says it is not logged in for this session's configuration folder; " +
        "log in there with /login (on macOS also check that the session has USER set)"
      );
    case "login-picker":
      return "Claude Code shows its login method picker; log in once in this session's configuration folder";
    case "added-folder-confirmation":
      return (
        "Claude Code asks to confirm a directory added with --add-dir, and an answer there holds for one session only; " +
        "start Claude Code once in that directory with this session's configuration folder and trust it there, " +
        'answer "Continue without using this MCP server" if it asks about a new MCP server, then /exit'
      );
    case "folder-trust-not-allowed":
      return (
        "Claude Code asks whether to trust this session's working folder; Nucleus confirms that only for " +
        "folders it created for its sessions, so answer it once by hand in this session's configuration folder"
      );
    case "resume-from-summary-stuck":
      return `the resume-from-summary screen came back after ${detail ?? "2"} answers`;
    case "not-ready":
      return (
        `the session did not become ready within ${detail ?? "the readiness timeout"} s; ` +
        "its screen, redacted, is in the local log of the process that started it"
      );
  }
}

/** A failed session start. Its message is the operator-facing notice (the
 *  name and the code-owned text), so every caller that shows
 *  `(e as Error).message` shows the named reason and never screen text. The
 *  window is closed before it is thrown, so no prompt is ever typed into a
 *  waiting session. */
export class StartError extends Error {
  constructor(
    public readonly reason: StartErrorName,
    public readonly detail?: string,
  ) {
    super(`The session did not start (${reason}): ${startErrorText(reason, detail)}.`);
    this.name = "StartError";
  }
}

/** The named error of a failing screen. */
export function startErrorOf(s: StartScreen): StartError | null {
  return s.action === "fail" ? new StartError(s.id as StartErrorName) : null;
}

/** The named error when `assess` finds a screen whose action is to fail. */
export function failingScreen(screen: string): StartError | null {
  const a = assess(screen);
  return a.kind === "screen" ? startErrorOf(a.screen) : null;
}

/** True when the message directly above the input row is the one-time
 *  auto-mode notice. */
export function showsAutoModeNotice(screen: string): boolean {
  const layout = new Layout(screen);
  return START_SCREENS.some((s) => s.id === "auto-mode-notice" && layout.matches(s.rule));
}

export const SCREEN_LINES = 8;
export const SCREEN_CHARS = 600;

/** The first non-empty lines of a screen, joined with " | ", bounded. */
export function firstLines(screen: string, lines = SCREEN_LINES, chars = SCREEN_CHARS): string {
  const joined = screen
    .split("\n")
    .map((l) => l.trim())
    .filter((l) => l !== "")
    .slice(0, lines)
    .join(" | ");
  return [...joined].slice(0, chars).join("");
}

/** The screen of a failed start for the local log only: credential shapes
 *  redacted (secret_filter), the query and fragment of every URL dropped
 *  (as core's broker::service::redact_for_log), identifiers and home folders
 *  redacted (diary.redact), then cut to SCREEN_LINES lines and SCREEN_CHARS
 *  characters. Never put it in an error, a database row or a message. */
export function screenForLog(screen: string): string {
  const shapes = redactCredentials(screen, { credentials: [] }).text;
  const urls = shapes.replace(/(\b[a-z][a-z0-9+.-]*:\/\/[^\s?#"'<>]*)[?#][^\s"'<>]*/giu, "$1?…");
  return firstLines(redactIdentifiers(urls));
}

/** Whether this start can show the one-time auto-mode notice: auto mode (or
 *  no mode, which is auto in current versions) and the configuration
 *  folder's `.claude.json` text (null when unreadable) does not record
 *  `hasSeenAutoModeEntryWarning: true`. Read only. */
export function autoModeNoticePossible(permissionMode: string | undefined, claudeJson: string | null): boolean {
  if (permissionMode !== undefined && permissionMode !== "auto") return false;
  if (claudeJson === null) return true;
  try {
    return (JSON.parse(claudeJson) as { hasSeenAutoModeEntryWarning?: unknown }).hasSeenAutoModeEntryWarning !== true;
  } catch {
    return true;
  }
}
