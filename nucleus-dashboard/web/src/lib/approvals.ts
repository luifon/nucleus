// Pure helpers for the approvals page (ADR-040).

import type { ApprovalKind, ApprovalRequest, ApprovalState } from "./api/approvals";

export const KIND_LABEL: Record<ApprovalKind, string> = {
  email_send: "email",
  mail_bulk: "bulk mail",
  calendar_invite: "calendar invite",
  form_submit: "form submission",
  git_push: "git push",
  delete: "delete",
};

/** States in which the operator can still answer. */
export const OPEN_STATES: readonly ApprovalState[] = ["pending"];

export function isOpen(r: Pick<ApprovalRequest, "state">): boolean {
  return OPEN_STATES.includes(r.state);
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
    destinations: strings(v.destinations),
    payload,
    input,
    site: typeof v.site === "string" ? v.site : null,
    notes: strings(v.notes),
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
