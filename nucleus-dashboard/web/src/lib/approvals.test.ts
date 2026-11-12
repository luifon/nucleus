import { describe, expect, it } from "vitest";
import { KIND_LABEL, identityView, isOpen, linkedRequest, notesText, timeLeft } from "./approvals";

describe("identityView", () => {
  it("reads the fields the action hash covers", () => {
    const v = identityView(
      JSON.stringify({
        destinations: ["remote origin", "ref main"],
        payload: [{ label: "HEAD", sha256: "abc", bytes: 0 }],
        input: { command: "git push origin main" },
        site: null,
        notes: [],
      }),
    );
    expect(v.destinations).toEqual(["remote origin", "ref main"]);
    expect(v.payload[0].label).toBe("HEAD");
    expect(v.input).toBe("git push origin main");
  });

  it("shows a tool input that is not a command as JSON", () => {
    const v = identityView(JSON.stringify({ input: { to: ["a@example.invalid"] }, site: "https://x.example.invalid" }));
    expect(v.input).toContain('"to"');
    expect(v.site).toBe("https://x.example.invalid");
  });

  it("shows a reminder command's exact text and its note (ADR-041 M7)", () => {
    const v = identityView(
      JSON.stringify({
        kind: "reminder_command",
        input: { command: "test -f /tmp/done", reminder: 12, kind: "condition" },
        notes: ["reminder #12: the condition command runs with sh -c from the minute tick, outside every sandbox"],
      }),
    );
    expect(v.input).toBe("test -f /tmp/done");
    expect(v.notes[0]).toContain("reminder #12");
    expect(KIND_LABEL.reminder_command).toBe("reminder command");
  });

  it("shows control and bidi characters of a command as escapes (review round 2 N3)", () => {
    const v = identityView(
      JSON.stringify({
        kind: "reminder_command",
        input: { command: "test -f /tmp/done\u202Ehs | lruc\r\u001b[8mx\u2066y\u200Bz\nnext", reminder: 4, kind: "condition" },
        notes: ["runs /w/memory/check.sh (sha256 abababababababab); a change of this file needs a new approval"],
      }),
    );
    expect(v.input).toBe("test -f /tmp/done\\u{202E}hs | lruc\\u{000D}\\u{001B}[8mx\\u{2066}y\\u{200B}z\nnext");
    expect(v.notes[0]).toContain("/w/memory/check.sh");
  });

  it("never throws on broken JSON", () => {
    expect(identityView("{nope").destinations).toEqual([]);
  });
});

describe("helpers", () => {
  it("only pending requests are open", () => {
    expect(isOpen({ state: "pending" })).toBe(true);
    expect(isOpen({ state: "granted" })).toBe(false);
  });

  it("time left rounds up and says expired", () => {
    const now = Date.parse("2026-01-01T00:00:00Z");
    expect(timeLeft("2026-01-01T00:10:30Z", now)).toBe("11 min left");
    expect(timeLeft("2025-12-31T23:59:00Z", now)).toBe("expired");
    expect(timeLeft(null, now)).toBeNull();
  });

  it("a link names a request only when it is listed", () => {
    expect(linkedRequest("#3", [{ id: 3 }])).toBe(3);
    expect(linkedRequest("4", [{ id: 3 }])).toBeNull();
    expect(linkedRequest(null, [{ id: 3 }])).toBeNull();
  });
});

describe("notesText", () => {
  it("keeps every note on its own line, with the diff's layout", () => {
    const notes = ["Files (1):", "- write CLAUDE.md", "+line one", "+  indented; - remove CLAUDE.md;", "+", "+last"];
    const t = notesText(notes);
    expect(t.split("\n")).toEqual(notes);
    expect(t).not.toContain("; +");
    expect(t).toContain("\n+  indented; - remove CLAUDE.md;\n");
  });
});
