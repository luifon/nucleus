// Pure helpers for the approvals page (ADR-040).

import type { ApprovalKind, ApprovalRequest, ApprovalState } from "./api/approvals";

export const KIND_LABEL: Record<ApprovalKind, string> = {
  email_send: "email",
  mail_bulk: "bulk mail",
  calendar_invite: "calendar invite",
  form_submit: "form submission",
  git_push: "git push",
  delete: "delete",
  reminder_command: "reminder command",
};

/** States in which the operator can still answer. */
export const OPEN_STATES: readonly ApprovalState[] = ["pending"];

export function isOpen(r: Pick<ApprovalRequest, "state">): boolean {
  return OPEN_STATES.includes(r.state);
}

/** Control characters (except the line feed) and the format, bidirectional
 *  and other invisible characters the approval notice escapes
 *  (`core/src/approvals/command_files.rs`, review round 2 N3). */
const HIDDEN =
  /[\u0000-\u0009\u000B-\u001F\u007F-\u009F\u00AD\u034F\u0600-\u0605\u061C\u06DD\u070F\u0890\u0891\u08E2\u115F\u1160\u17B4\u17B5\u180B-\u180F\u200B-\u200F\u2028-\u202E\u2060-\u206F\u2800\u3164\uE000-\uF8FF\uFE00-\uFE0F\uFEFF\uFFA0\uFFF0-\uFFFB]|\u{110BD}|\u{110CD}|[\u{13430}-\u{1343F}]|[\u{1BCA0}-\u{1BCA3}]|[\u{1D173}-\u{1D17A}]|[\u{E0000}-\u{E0FFF}]|[\u{F0000}-\u{10FFFF}]/gu;

/** `s` with every hidden character written as `\u{XXXX}`, so the page shows
 *  one visible sign for each character that runs. */
export function visible(s: string): string {
  return s.replace(HIDDEN, (c) => `\\u{${c.codePointAt(0)!.toString(16).toUpperCase().padStart(4, "0")}}`);
}

/** What the page shows of the resolved action: the fields the action hash
 *  covers, read from `identity_json`. Unknown or broken JSON gives empty
 *  fields rather than an error. */
export type IdentityView = {
  destinations: string[];
  payload: { label: string; sha256: string; bytes: number }[];
  input: string;
  site: string | null;
  notes: string[];
};

export function identityView(identityJson: string): IdentityView {
  let v: Record<string, unknown> = {};
  try {
    const parsed = JSON.parse(identityJson);
    if (parsed && typeof parsed === "object") v = parsed as Record<string, unknown>;
  } catch {
    /* keep empty */
  }
  const strings = (x: unknown) => (Array.isArray(x) ? x.filter((s): s is string => typeof s === "string") : []);
  const payload = Array.isArray(v.payload)
    ? v.payload.flatMap((p) => {
        if (!p || typeof p !== "object") return [];
        const o = p as Record<string, unknown>;
        return [{ label: String(o.label ?? ""), sha256: String(o.sha256 ?? ""), bytes: Number(o.bytes ?? 0) }];
      })
    : [];
  const input = v.input && typeof v.input === "object" && typeof (v.input as Record<string, unknown>).command === "string"
    ? String((v.input as Record<string, unknown>).command)
    : v.input === undefined
      ? ""
      : JSON.stringify(v.input, null, 2);
  return {
    destinations: strings(v.destinations).map(visible),
    payload,
    input: visible(input),
    site: typeof v.site === "string" ? visible(v.site) : null,
    notes: strings(v.notes).map(visible),
  };
}

/** "12 min left" for a background request, null for one without expiry. */
export function timeLeft(expiresAt: string | null, now: number): string | null {
  if (!expiresAt) return null;
  const ms = Date.parse(expiresAt) - now;
  if (Number.isNaN(ms)) return null;
  if (ms <= 0) return "expired";
  const min = Math.ceil(ms / 60_000);
  return `${min} min left`;
}

/** The request number a `?request=` link names, if it is in the list. */
export function linkedRequest(param: string | null, list: Pick<ApprovalRequest, "id">[]): number | null {
  if (!param) return null;
  const n = Number(param.replace(/^#/, ""));
  return Number.isInteger(n) && list.some((r) => r.id === n) ? n : null;
}

/** The request's notes as preformatted text, one note per line (review N2):
 * a diff in the notes keeps its line breaks, indentation and blank lines,
 * and a note's text can never pass for a separator between notes. */
export function notesText(notes: string[]): string {
  return notes.join("\n");
}
