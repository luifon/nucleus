// The screens Claude Code can show before its input prompt, in one table
// (ADR-049 package "runner"). Mirror of core/src/runner/start_screens.rs;
// the shared fixtures are core/testdata/start_screens.json.
//
// Every marker is text of the screen itself: from screens seen on real
// machines (the test-instance evidence, the existing tests) or from the
// string table of the installed Claude Code binary (2.1.327). No marker is
// invented. A screen not in the table that keeps the prompt from showing
// fails the start after the readiness timeout with the "not-ready" error,
// which carries the first lines of the screen.

export type ScreenAction = "answer-trust" | "answer-resume-from-summary" | "wait-out" | "fail";

export type ScreenId =
  | "not-logged-in"
  | "login-picker"
  | "added-folder-confirmation"
  | "folder-trust"
  | "resume-from-summary"
  | "auto-mode-notice";

/** How a marker is matched: anywhere on the screen; or a line that starts
 *  with `start` after its leading spaces and glyphs (and contains `with`
 *  when given), so a conversation shown again on --resume that quotes the
 *  text inside a sentence does not match. */
export type Marker = { anywhere: string } | { lineStart: string; with?: string };

export interface StartScreen {
  id: ScreenId;
  marker: Marker;
  action: ScreenAction;
}

/** The table, in the order it is checked: failing screens first. */
export const START_SCREENS: readonly StartScreen[] = [
  { id: "not-logged-in", marker: { lineStart: "Not logged in", with: "Please run /login" }, action: "fail" },
  { id: "login-picker", marker: { lineStart: "Select login method:" }, action: "fail" },
  { id: "added-folder-confirmation", marker: { lineStart: "Adding a new directory:" }, action: "fail" },
  { id: "folder-trust", marker: { anywhere: "trust this folder" }, action: "answer-trust" },
  { id: "resume-from-summary", marker: { anywhere: "Resume from summary" }, action: "answer-resume-from-summary" },
  {
    id: "auto-mode-notice",
    marker: { anywhere: "Auto mode lets Claude handle permission prompts automatically" },
    action: "wait-out",
  },
];

/** A screen line without its leading spaces and non-text glyphs. */
function lineBody(line: string): string {
  return line.replace(/^[^\p{L}\p{N}]+/u, "");
}

export function markerMatches(m: Marker, screen: string): boolean {
  if ("anywhere" in m) return screen.includes(m.anywhere);
  return screen
    .split("\n")
    .some((l) => lineBody(l).startsWith(m.lineStart) && (m.with === undefined || l.includes(m.with)));
}

/** The first screen of the table that `screen` shows. */
export function classifyScreen(screen: string): StartScreen | null {
  return START_SCREENS.find((s) => markerMatches(s.marker, screen)) ?? null;
}

/** The named reasons a session start fails (mirror of core's StartError). */
export type StartErrorName =
  | "not-logged-in"
  | "login-picker"
  | "added-folder-confirmation"
  | "resume-from-summary-stuck"
  | "not-ready";

/** Code-owned English text for the operator, per reason. */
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
      return "Claude Code asks to confirm a directory added with --add-dir; Nucleus has no rule to answer it, answer it once by hand";
    case "resume-from-summary-stuck":
      return `the resume-from-summary screen came back after ${detail ?? "2"} answers`;
    case "not-ready":
      return `the input prompt did not become ready in time; its screen shows: ${detail ?? ""}`;
  }
}

/** A failed session start. Its message is the operator-facing notice (the
 *  name and the code-owned text), so every caller that shows
 *  `(e as Error).message` shows the named reason. The window is closed
 *  before it is thrown, so no prompt is ever typed into a waiting session. */
export class StartError extends Error {
  constructor(
    public readonly reason: StartErrorName,
    public readonly detail?: string,
  ) {
    super(`The session did not start (${reason}): ${startErrorText(reason, detail)}.`);
    this.name = "StartError";
  }
}

/** The named error when `screen` shows a screen whose action is to fail. */
export function failingScreen(screen: string): StartError | null {
  const s = START_SCREENS.find((x) => x.action === "fail" && markerMatches(x.marker, screen));
  if (!s) return null;
  return new StartError(s.id as StartErrorName);
}

export function showsAutoModeNotice(screen: string): boolean {
  return START_SCREENS.some((s) => s.id === "auto-mode-notice" && markerMatches(s.marker, screen));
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
