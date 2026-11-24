// Checked session output (ADR-044). Mirror of the failure rule in
// core/src/checked_output/failures.rs; both run
// core/testdata/checked_output_vectors.json.
//
// Before the engine sends a turn's reply, code adds notes:
// - a tool failure of the turn (a `tool_result` with `is_error: true` that
//   no later success of the same tool answered) that the reply does not
//   mention: "A step failed: <tool>";
// - a statement about Nucleus's own actions ("I sent", "agendei") that no
//   store row confirms, or whose kind has no durable record. Statements are
//   found and checked by `nucleus actions check` (core/src/checked_output),
//   the one implementation of the patterns and the store reads.
// The note texts are code-owned (texts.ts, `[whatsapp.texts]`).

import { workspaceChildEnv } from "./workspace_env.js";
import { execFile } from "node:child_process";

/** Tool calls and failures of one turn. The turn tracker keeps one per open
 *  turn. Recovery rule: a later success of the same tool answers its
 *  failures. A refused call is a failure. */
export class FailureLog {
  private readonly names = new Map<string, string>();
  private failed: string[] = [];

  reset(): void {
    this.names.clear();
    this.failed = [];
  }

  /** The tool calls of an assistant record's `message`. */
  assistant(msg: any): void {
    if (!Array.isArray(msg?.content)) return;
    for (const b of msg.content) {
      if (b?.type === "tool_use" && typeof b.id === "string" && typeof b.name === "string") this.names.set(b.id, b.name);
    }
  }

  /** The `tool_result` blocks of a user record's content. */
  toolResults(items: any[]): void {
    for (const b of items) {
      if (b?.type !== "tool_result") continue;
      const name = (typeof b.tool_use_id === "string" && this.names.get(b.tool_use_id)) || UNKNOWN_TOOL;
      if (b.is_error === true) this.failed.push(name);
      else this.failed = this.failed.filter((f) => f !== name);
    }
  }

  /** One transcript record (assistant or user). */
  record(v: any): void {
    if (v?.type === "assistant" && v.message) this.assistant(v.message);
    else if (v?.type === "user" && Array.isArray(v.message?.content)) this.toolResults(v.message.content);
  }

  /** The failed tools no later success answered, each once, in order. */
  failures(): string[] {
    return [...new Set(this.failed)];
  }
}

export const UNKNOWN_TOOL = "unknown tool";

/** The unanswered tool failures of a JSONL text. */
export function toolFailuresInJsonl(text: string): string[] {
  const log = new FailureLog();
  for (const line of text.split("\n")) {
    const l = line.trim();
    if (!l) continue;
    try {
      log.record(JSON.parse(l));
    } catch {
      /* a partial line */
    }
  }
  return log.failures();
}

/** Statements of failure, English and Portuguese. Must match FAILURE_WORDS
 *  in core/src/checked_output/failures.rs. */
export const FAILURE_WORDS =
  /\b(fail\w*|error\w*|unsuccessful\w*|did not succeed|didn't succeed|went wrong|timed out|couldn't|could not|can't|cannot|unable|didn't work|did not work|wasn't able|was not able|refus\w*|denied|blocked|not possible|falh\w*|erro\w*|deu errado|não deu certo|nao deu certo|sem sucesso|malsucedid\w*|não consegu\w*|nao consegu\w*|não foi possível|nao foi possivel|não deu|nao deu|não funcionou|nao funcionou|bloquead\w*|negad\w*|recusad\w*)/gu;

/** A negation right before a failure word ("no errors", "didn't fail",
 *  "não falhou"). Must match NEGATED_BEFORE in failures.rs. JavaScript's
 *  `\b` is ASCII-only, so the start is written as "not preceded by a
 *  letter or digit". */
const NEGATED_BEFORE =
  /(?<![\p{L}\p{N}_])(no|not|never|without|zero|didn't|don't|doesn't|wasn't|weren't|isn't|aren't|hasn't|haven't|sem|nenhum|nenhuma|não|nao|nunca)\s+(\S+\s+)?$/u;

/** A word right after a failure word that denies it ("error-free"). Must
 *  match NEGATED_AFTER in failures.rs. */
const NEGATED_AFTER = /^[-\s]?free(?![\p{L}\p{N}_])/u;

const fold = (s: string) => s.toLowerCase().replace(/’/g, "'");

/** True when the folded reply states that something failed: a failure word
 *  that no negation denies. */
function statesFailure(r: string): boolean {
  for (const m of r.matchAll(FAILURE_WORDS)) {
    const start = m.index ?? 0;
    const end = start + m[0].length;
    if (m[0].endsWith("less") || NEGATED_BEFORE.test(r.slice(0, start)) || NEGATED_AFTER.test(r.slice(end))) continue;
    return true;
  }
  return false;
}

const escapeRe = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

/** True when `name` appears in `r` as a whole token ("read" is not in
 *  "ready"). */
function namesTool(r: string, name: string): boolean {
  if (Array.from(name).length < 3) return false;
  return new RegExp(`(?:^|[^\\p{L}\\p{N}_])${escapeRe(name)}(?:$|[^\\p{L}\\p{N}_])`, "u").test(r);
}

/** True when `reply` mentions the failure of `tool`: a statement of failure
 *  that is not denied, the tool's name as a whole token, or the last part of
 *  an MCP tool's name. */
export function mentionsFailure(reply: string, tool: string): boolean {
  const r = fold(reply);
  if (statesFailure(r)) return true;
  const t = fold(tool);
  if (namesTool(r, t)) return true;
  const parts = t.split("__");
  const last = parts[parts.length - 1];
  return last !== t && namesTool(r, last);
}

/** The failures `reply` does not mention: each needs a note. */
export function unmentionedFailures(reply: string, failures: readonly string[]): string[] {
  return failures.filter((t) => !mentionsFailure(reply, t));
}

/** The ADR-044 action kinds (snake_case keys, as `nucleus actions` prints). */
export type ActionKind =
  | "whatsapp_message"
  | "reminder_scheduled"
  | "reminder_fired"
  | "reminder_cancelled"
  | "task_started"
  | "task_finished"
  | "task_delivered"
  | "push"
  | "draft_pr"
  | "issue_comment"
  | "discord_message";

export interface Finding {
  kind: ActionKind;
  reference?: string;
  verdict: "confirmed" | "not_found" | "not_checkable";
}

/** What the statement check returned: the findings, or why it could not
 *  run (logged; the reply gets the `actionCheckFailed` note). */
export type CheckResult = { findings: Finding[] } | { error: string };

/** The store-backed half of ADR-044 the engine uses. `chat` limits a check
 *  or a list to one chat's actions (a group, another contact's DM); null =
 *  the operator's scope (everything). The engine passes null only for the
 *  operator's own DM, decided by `isOperatorId`. */
export interface ActionStores {
  check(reply: string, turnStartedMs: number, chat: string | null): Promise<CheckResult>;
  /** The code-built action list, or null when it could not be built. */
  list(chat: string | null): Promise<string | null>;
}

/** How long one `nucleus actions` call may take before it is stopped. Only
 *  the reply it checks waits for it; other chats go on. */
export const ACTIONS_TIMEOUT_MS = 15_000;

/** ActionStores backed by the `nucleus actions` command. Asynchronous: the
 *  command runs as a child process while the event loop serves every other
 *  chat, the queue drain and the socket. The command reads at most a fixed
 *  number of rows per store and checks at most a fixed number of
 *  statements, and is stopped after `timeoutMs`. A missing binary is an
 *  error for `check` (the note says the statements were not checked) and no
 *  list for `list`. */
export function nucleusActionStores(
  bin: string | null,
  cwd: string,
  log: { warn(obj: object, msg: string): void },
  timeoutMs = ACTIONS_TIMEOUT_MS,
): ActionStores {
  const run = (args: string[], input: string): Promise<string> =>
    new Promise((resolve, reject) => {
      const child = execFile(
        bin!,
        ["actions", ...args],
        { cwd, env:workspaceChildEnv(cwd), encoding: "utf8", timeout: timeoutMs, maxBuffer: 4 * 1024 * 1024 },
        (err, stdout) => (err ? reject(err) : resolve(stdout)),
      );
      child.stdin?.on("error", () => {});
      child.stdin?.end(input);
    });
  return {
    async check(reply, turnStartedMs, chat) {
      if (!bin) return { error: "the nucleus binary is not built" };
      try {
        const args = ["check", "--turn-started", new Date(turnStartedMs).toISOString()];
        if (chat) args.push("--chat", chat);
        const out = JSON.parse(await run(args, reply)) as { findings?: Finding[] };
        return { findings: Array.isArray(out.findings) ? out.findings : [] };
      } catch (err) {
        log.warn({ err: (err as Error).message }, "checked output: `nucleus actions check` failed");
        return { error: "a store could not be read" };
      }
    },
    async list(chat) {
      if (!bin) return null;
      try {
        const args = ["list"];
        if (chat) args.push("--chat", chat);
        const out = (await run(args, "")).trim();
        return out || null;
      } catch (err) {
        log.warn({ err: (err as Error).message }, "checked output: `nucleus actions list` failed");
        return null;
      }
    },
  };
}

/** Texts the notes use (a subset of BotTexts). */
export interface NoteTexts {
  stepFailed: string;
  actionNotFound: string;
  actionNotCheckable: string;
  actionCheckFailed: string;
  actionLabels: Record<string, string>;
}

const fillVars = (tpl: string, vars: Record<string, string>) =>
  tpl.replace(/\{(\w+)\}/g, (m, k: string) => (k in vars ? vars[k] : m));

/** How a note names a finding's action, with the store identifier the
 *  statement named. Mirror of `notes::action_label` in Rust. */
export function actionLabel(labels: Record<string, string>, f: Finding): string {
  const base = labels[f.kind] ?? f.kind;
  if (!f.reference) return base;
  if (f.kind.startsWith("reminder_")) return `${base} (#${f.reference})`;
  if (f.kind === "push" || f.kind === "draft_pr" || f.kind === "issue_comment") return `${base} (item #${f.reference})`;
  return `${base} (${f.reference})`;
}

/** The note lines: one per unmentioned failure, one per statement no record
 *  confirms or that cannot be checked, one when the check could not run. */
export function noteLines(
  texts: NoteTexts,
  unmentioned: readonly string[],
  check: CheckResult | null,
): string[] {
  const out = unmentioned.map((tool) => fillVars(texts.stepFailed, { tool }));
  if (check && "error" in check) {
    out.push(fillVars(texts.actionCheckFailed, { error: check.error }));
  } else if (check) {
    for (const f of check.findings) {
      if (f.verdict === "confirmed") continue;
      const tpl = f.verdict === "not_found" ? texts.actionNotFound : texts.actionNotCheckable;
      const line = fillVars(tpl, { action: actionLabel(texts.actionLabels, f) });
      if (!out.includes(line)) out.push(line);
    }
  }
  return out;
}

/** `reply`, then the note lines after a blank line; unchanged for none. */
export function withNotes(reply: string, lines: readonly string[]): string {
  if (lines.length === 0) return reply;
  return `${reply.trimEnd()}\n\n${lines.join("\n")}`;
}
