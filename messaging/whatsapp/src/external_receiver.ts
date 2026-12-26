// The external receiver of the operator's DM (ADR-056).
//
// While the chat session is off (`memory/whatsapp-dm-chat.off`), a program
// outside Nucleus answers the operator. This module runs that program's
// command once per recorded DM message, with one JSON object on standard
// input. WHATSAPP_EXTERNAL_RECEIVER_COMMAND in `.env` names the command.
//
// The queue is the table `external_delivery` of memory/whatsapp.db
// (WorkStore, operator_dm.ts). A row is written in the same transaction as
// the message, and only exit code 0 marks it delivered. One command runs at
// a time, oldest message first: a message that fails is retried with a
// growing wait, and the messages after it wait for it.
//
// A run that ended with 0 is never repeated. When the bot itself dies while
// the command runs, the outcome is unknown and the message is sent again
// after the restart; the JSON's `id` is the same in both runs.

import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import type { DocStore } from "./docstore.js";
import type { DeliveryRow, WorkStore } from "./operator_dm.js";
import { filterOutbound, type SecretRules } from "./secret_filter.js";

export const RECEIVER_ENV_KEY = "WHATSAPP_EXTERNAL_RECEIVER_COMMAND";

/** Wait after the first failure; it doubles per failure up to the cap. */
export const RETRY_FIRST_MS = 5_000;
export const RETRY_MAX_MS = 5 * 60_000;
/** A message still being handled after this long no longer holds back the
 *  messages that arrived after it. */
export const HOLD_MAX_MS = 10 * 60_000;
/** Time between SIGTERM and SIGKILL for a run that must end. */
const KILL_GRACE_MS = 2_000;
/** Wait for the last output of a process that has ended. */
const DRAIN_MS = 250;
/** Bytes kept of each output stream, and characters of it in the log. */
const OUTPUT_KEEP_BYTES = 16 * 1024;
const OUTPUT_LOG_CHARS = 2_000;

/** The variables the command gets. The bot's environment holds every value
 *  of `.env`; the receiver is another program and gets none of them. */
const ENV_KEYS = ["HOME", "USER", "LOGNAME", "SHELL", "PATH", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "TZ"];

/** The setting: absent, a command, or a value that cannot be run. */
export type ReceiverSetting = { argv: string[] } | { error: string } | null;

/** Split the setting into program and arguments. Spaces separate; single or
 *  double quotes keep spaces in an argument. No shell reads it: no
 *  variables, `~`, globs or backslash escapes. The program must be an
 *  absolute path (launchd gives the bot no shell PATH). Pure. */
export function parseReceiverCommand(raw: string | undefined): ReceiverSetting {
  if (!raw?.trim()) return null;
  const argv: string[] = [];
  let word: string | null = null;
  let quote: string | null = null;
  for (const c of raw) {
    if (quote) {
      if (c === quote) quote = null;
      else word += c;
    } else if (c === '"' || c === "'") {
      quote = c;
      word ??= "";
    } else if (/\s/.test(c)) {
      if (word !== null) argv.push(word);
      word = null;
    } else {
      word = (word ?? "") + c;
    }
  }
  if (quote) return { error: `${RECEIVER_ENV_KEY} has a quote that is not closed` };
  if (word !== null) argv.push(word);
  if (!path.isAbsolute(argv[0])) return { error: `${RECEIVER_ENV_KEY} must start with an absolute path` };
  return { argv };
}

export function retryDelayMs(failures: number): number {
  return Math.min(RETRY_FIRST_MS * 2 ** Math.min(Math.max(failures, 1) - 1, 20), RETRY_MAX_MS);
}

/** The JSON object on the command's standard input. */
export interface ReceiverMessage {
  version: 1;
  /** `work_inbound.id`: the same in every run for one message. */
  id: number;
  message_id: string;
  /** When the message reached the bot, ISO 8601 UTC. */
  received_at: string;
  kind: "text" | "voice" | "document" | "image";
  forwarded: boolean;
  /** Message text, transcript, or caption ("" for a file without one). */
  text: string;
  file: null | {
    /** The document library's id; null when the file could not be stored. */
    document_id: string | null;
    /** Absolute path; null when the file was not stored or is gone. */
    path: string | null;
    name: string;
    /** The name in the library. */
    library_name: string | null;
    type: string;
    bytes: number | null;
    /** Why the file could not be stored, else null. */
    error: string | null;
  };
  /** The message this one replies to, or null. */
  quoted: null | {
    message_id: string;
    author: "operator" | "bot" | "unknown";
    /** null when the bot does not have the content. */
    text: string | null;
  };
}

/** The file's path is read from the library at each run, so it stays right
 *  when the library folder is moved. */
export function receiverMessage(row: DeliveryRow, docs: Pick<DocStore, "get" | "pathFor">): ReceiverMessage {
  const doc = row.file?.docId ? docs.get(row.file.docId) : null;
  const file = doc && docs.pathFor(doc);
  return {
    version: 1,
    id: row.id,
    message_id: row.waMsgId,
    received_at: row.receivedAt,
    kind: row.kind,
    forwarded: row.forwarded,
    text: row.text,
    file: row.file && {
      document_id: row.file.docId,
      path: file && fs.existsSync(file) ? file : null,
      name: row.file.name,
      library_name: doc?.logicalName ?? null,
      type: row.file.type,
      bytes: doc?.bytes ?? null,
      error: row.file.error,
    },
    quoted: row.quoted && {
      message_id: row.quoted.msgId,
      author: row.quoted.author,
      text: row.quoted.text,
    },
  };
}

export interface RunResult {
  /** null = exit code 0 in time; otherwise why the run failed. */
  error: string | null;
  stdout: string;
  stderr: string;
}

function signalGroup(child: ChildProcess, signal: NodeJS.Signals): void {
  if (!child.pid) return;
  try {
    process.kill(-child.pid, signal);
  } catch {
    /* the group has ended */
  }
}

/** Run the command once, without a shell, in its own process group. A run
 *  past `timeoutMs` is a failure whatever its exit code; its group is
 *  ended. */
export function runReceiver(
  argv: string[],
  input: string,
  o: { cwd: string; timeoutMs: number; onStart?: (child: ChildProcess) => void },
): Promise<RunResult> {
  return new Promise((resolve) => {
    const env: NodeJS.ProcessEnv = {};
    for (const k of ENV_KEYS) if (process.env[k] !== undefined) env[k] = process.env[k];
    const start = () => spawn(argv[0], argv.slice(1), { cwd: o.cwd, env, detached: true, stdio: ["pipe", "pipe", "pipe"] });
    let child: ReturnType<typeof start>;
    try {
      child = start();
    } catch (e) {
      resolve({ error: `could not start: ${(e as Error).message}`, stdout: "", stderr: "" });
      return;
    }
    const keep = (stream: NodeJS.ReadableStream) => {
      const parts: Buffer[] = [];
      let size = 0;
      stream.on("data", (b: Buffer) => {
        if (size < OUTPUT_KEEP_BYTES) parts.push(b.subarray(0, OUTPUT_KEEP_BYTES - size));
        size += b.length;
      });
      stream.on("error", () => {});
      return () => Buffer.concat(parts).toString("utf8");
    };
    const stdout = keep(child.stdout);
    const stderr = keep(child.stderr);
    let timedOut = false;
    let settled = false;
    const timer = setTimeout(() => {
      timedOut = true;
      signalGroup(child, "SIGTERM");
      // The whole group gets the grace time, also when the command itself
      // ends first. The run then ends even if the system could not end the
      // process, so one run cannot block the queue for good.
      setTimeout(() => {
        signalGroup(child, "SIGKILL");
        setTimeout(() => finish(`timed out after ${o.timeoutMs} ms`), DRAIN_MS);
      }, KILL_GRACE_MS);
    }, o.timeoutMs);
    const finish = (error: string | null) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      child.stdout.destroy();
      child.stderr.destroy();
      resolve({ error, stdout: stdout(), stderr: stderr() });
    };
    child.on("error", (e) => finish(`could not start: ${e.message}`));
    child.on("exit", (code, signal) => {
      if (timedOut) return;
      clearTimeout(timer);
      const error = code === 0 ? null : signal ? `ended by ${signal}` : `exit code ${code}`;
      // Read the rest of the output. A process the command left running can
      // hold the streams open, so the wait has a limit.
      child.on("close", () => finish(error));
      setTimeout(() => finish(error), DRAIN_MS);
    });
    // A command that exits without reading its input gives EPIPE here; its
    // exit code decides.
    child.stdin.on("error", () => {});
    child.stdin.end(input);
    o.onStart?.(child);
  });
}

export interface ReceiverDeps {
  setting: { argv: string[] } | { error: string };
  timeoutMs: number;
  cwd: string;
  store: Pick<WorkStore, "nextDelivery" | "markDelivered" | "markDeliveryFailed">;
  docs: Pick<DocStore, "get" | "pathFor">;
  rules: () => SecretRules;
  log: {
    info(o: object, m: string): void;
    warn(o: object, m: string): void;
    error(o: object, m: string): void;
  };
  run?: typeof runReceiver;
  now?: () => number;
}

export class ExternalReceiver {
  private running: Promise<void> | null = null;
  private child: ChildProcess | null = null;
  private stopping = false;
  /** Arrival times of the messages still being handled. */
  private readonly holds = new Set<{ atMs: number }>();
  /** A message whose run ended with 0 but whose row could not be written:
   *  the write is repeated, the command is not. */
  private unsaved: number | null = null;

  constructor(private readonly d: ReceiverDeps) {}

  /** A message that arrived at `atMs` is being handled (a voice memo is
   *  transcribed, a file is downloaded). Messages that arrived later wait
   *  until the returned function is called. */
  hold(atMs: number): () => void {
    const h = { atMs };
    this.holds.add(h);
    return () => void this.holds.delete(h);
  }

  /** Deliver every message that is due. Called every second; a call while
   *  another one works does nothing. */
  async tick(): Promise<void> {
    if (this.running || this.stopping) return;
    this.running = this.deliverDue();
    try {
      await this.running;
    } finally {
      this.running = null;
    }
  }

  /** End deliveries for a bot stop: wait `graceMs` for the current run, then
   *  end it. Its message is sent again after the restart. */
  async stop(graceMs = 3_000): Promise<void> {
    this.stopping = true;
    if (!this.running) return;
    await Promise.race([this.running.catch(() => {}), new Promise((r) => setTimeout(r, graceMs))]);
    this.kill();
  }

  /** End the current run now (also at an exit without `stop`). */
  kill(): void {
    if (this.child) signalGroup(this.child, "SIGKILL");
  }

  private async deliverDue(): Promise<void> {
    if ("error" in this.d.setting) return;
    const now = this.d.now ?? Date.now;
    while (!this.stopping) {
      if (this.unsaved !== null) {
        this.d.store.markDelivered(this.unsaved, now());
        this.unsaved = null;
      }
      const row = this.d.store.nextDelivery();
      if (!row || row.nextAttemptAt > now()) return;
      const arrived = Date.parse(row.receivedAt);
      for (const h of this.holds) {
        if (h.atMs < arrived && now() - h.atMs < HOLD_MAX_MS) return;
      }
      if (!(await this.deliver(row, this.d.setting.argv, now))) return;
    }
  }

  /** One run for one message. True when it was delivered. */
  private async deliver(row: DeliveryRow, argv: string[], now: () => number): Promise<boolean> {
    let res: RunResult;
    try {
      const input = `${JSON.stringify(receiverMessage(row, this.d.docs))}\n`;
      res = await (this.d.run ?? runReceiver)(argv, input, {
        cwd: this.d.cwd,
        timeoutMs: this.d.timeoutMs,
        onStart: (c) => (this.child = c),
      });
    } catch (e) {
      res = { error: `could not run: ${(e as Error).message}`, stdout: "", stderr: "" };
    } finally {
      this.child = null;
    }
    // Before anything that can throw: this message must not run again.
    if (res.error === null) {
      this.unsaved = row.id;
      this.d.store.markDelivered(row.id, now());
      this.unsaved = null;
    }
    const about = { id: row.id, kind: row.kind, attempt: row.attempts + 1, stdout: this.forLog(res.stdout), stderr: this.forLog(res.stderr) };
    if (res.error === null) {
      this.d.log.info(about, "whatsapp: message delivered to the external receiver");
      return true;
    }
    // Ended by our own stop: not the receiver's failure.
    if (this.stopping) return false;
    const error = this.forLog(res.error);
    const delayMs = retryDelayMs(row.attempts + 1);
    this.d.store.markDeliveryFailed(row.id, error, now() + delayMs);
    this.d.log.warn({ ...about, err: error, retryInMs: delayMs }, "whatsapp: external receiver failed — will retry");
    return false;
  }

  /** Filtered like text for a shared audience: credentials, identifiers,
   *  denylist words and PII patterns are redacted. Filtered before the cut,
   *  so a value on the cut is not half shown. */
  private forLog(text: string): string {
    const t = filterOutbound(text.trim(), this.d.rules(), { audience: "shared", progress: false, note: "" }).text.trim();
    return t.length > OUTPUT_LOG_CHARS ? `${t.slice(0, OUTPUT_LOG_CHARS)} [cut]` : t;
  }
}
