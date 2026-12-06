// Long-lived interactive `claude` sessions driven via tmux.
//
// TS counterpart of `nucleus_core::claude_session` — same architecture:
// spawn `claude` in a tmux window, type every message into the pane as
// keyboard input (ADR-033), tail the session transcript JSONL for assistant
// turns. No TUI scraping.

import { workspaceChildEnv } from "./workspace_env.js";
import { spawn, spawnSync, exec } from "node:child_process";
import { promisify } from "node:util";
import { promises as fs } from "node:fs";
import { accessSync, constants, mkdirSync, readFileSync, realpathSync, statSync, writeFileSync } from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { randomUUID } from "node:crypto";

import * as runlog from "./runlog.js";
import { sandboxSettings, type WriteProfile } from "./sandbox.js";
import { claudeConfigDir, claudeHome, sessionAllowedTools, sessionDenyRules, sessionTestRoot } from "./instance.js";
import {
  MCP_SCREEN_KEYS,
  StartError,
  assess,
  autoModeNoticePossible,
  mcpScreenKey,
  screenForLog,
  showsAutoModeNotice,
  startErrorOf,
} from "./start_screens.js";
import { readSettings, SESSION_START_MAX_MS, requirePermit } from "./swarm_gate.js";

const execAsync = promisify(exec);

/** The program a session runs in (ADR-049 §4.2). The bot has one
 *  implementation, Claude Code; core (Rust) also has the second vendor's
 *  one-shot runner. */
export type RunnerId = "claude-code";

export interface SpawnOptions {
  /** Which runner starts the session. Required at a start (`StartOptions`). */
  runner?: RunnerId;
  /** The model the session starts with (`--model`). Unset = the program's
   *  configured default, which is what every caller passes today; the
   *  fallback-model retry overrides it. Required at a start, as a value or
   *  `undefined` (`StartOptions`). */
  model?: string;
  workspaceRoot: string;
  appendSystemPrompt?: string;
  permissionMode?: string;
  disallowedTools?: string[];
  /** Tool patterns to pre-approve so the auto-mode classifier doesn't
   *  prompt or block them. Same pattern syntax as disallowedTools,
   *  e.g. `Bash(npm test:*)`. */
  allowedTools?: string[];
  addDirs?: string[];
  tmuxSession: string;
  windowName?: string;
  /** ms to wait for the TUI input prompt to appear. */
  readyTimeoutMs?: number;
  /** If set, resume that existing claude session via `--resume`. */
  resumeSessionId?: string;
  /** Registry agent name (ADR-016). When set, each spawn appends a row to
   *  `memory/logs/<agent>/runs.jsonl` pointing at the transcript, and the
   *  session runs with NUCLEUS_AGENT=<label> (the operator CLIs attribute
   *  its agent messages by it). */
  agentLabel?: string;
  /** Extra environment variables for the `claude` process and every tool
   *  command it runs (ADR-033: a DM chat session's NUCLEUS_TASK_SCOPE).
   *  Names must match [A-Z_][A-Z0-9_]*. */
  env?: Record<string, string>;
  /** Kind of session, set as NUCLEUS_SESSION in the `claude` start
   *  environment (ADR-033, proc_tree.ts): `chat`, `braindump`, `job`, or
   *  the default `agent`. The operator CLIs and the send scripts decide
   *  what a caller may do from it. */
  sessionKind?: string;
  /** The write sandbox profile (ADR-041 layer 2); default `agentic`. The
   *  `--settings` value comes from `sandboxSettings` (sandbox.ts). */
  sandboxProfile?: WriteProfile;
}

/** `env K='v' … ` for the launch command, or "" when there is nothing to
 *  set. Names are not quoted, so they are restricted; values are quoted.
 *  Mirror of core's env_prefix. Pure. */
export function envPrefix(env: Record<string, string>): string {
  const entries = Object.entries(env);
  if (entries.length === 0) return "";
  let out = "env ";
  for (const [k, v] of entries) {
    if (!/^[A-Z_][A-Z0-9_]*$/.test(k)) {
      throw new Error(`invalid environment variable name for a session: ${JSON.stringify(k)}`);
    }
    out += `${k}=${shellQuote(v)} `;
  }
  return out;
}

export interface AskOptions {
  maxWaitMs?: number;
  /** "No new transcript lines for this long" → claude is done. */
  quiescentMs?: number;
  /** Only return once the model's turn actually ended (an assistant
   *  message with `stop_reason: "end_turn"`), instead of returning the
   *  last assistant text after `quiescentMs` of silence. Set this for
   *  agentic, multi-step asks (read context → call tools → produce a
   *  final JSON/answer): without it, a narration line emitted before a
   *  tool call — which carries `stop_reason: "tool_use"`, not
   *  `end_turn` — gets returned as the reply if the model then pauses
   *  >quiescentMs (e.g. reading files). That's how a braindump plan came
   *  back as "Ack posted. Reading the two reference braindumps…" instead
   *  of the ops JSON. Mirrors nucleus_core's `await_turn_complete`
   *  (cfe6238). Bounded by `maxWaitMs`; on timeout we throw rather than
   *  return mid-turn narration. */
  awaitTurnComplete?: boolean;
}

export interface AskResult {
  reply: string;
  sessionId: string;
  elapsedMs: number;
  wasColdSpawn: boolean;
  /** Absolute path to the session transcript (ADR-016). */
  transcriptPath: string;
}

const DEFAULT_ASK: Required<AskOptions> = {
  maxWaitMs: 180_000,
  quiescentMs: 3_000,
  awaitTurnComplete: false,
};

/** Prepend a fresh wall-clock context line to every payload. Long-lived
 *  SessionPool sessions otherwise stay anchored to spawn-day "today" —
 *  the model has no built-in clock, and a single `date` call at session
 *  start gets carried as the anchor for every turn after. Recomputing
 *  per ask() keeps "tomorrow"/"in N hours" reasoning honest. */
export function withDatePreamble(message: string): string {
  const now = new Date();
  const tz = process.env.TZ || process.env.NUCLEUS_TZ || "America/Sao_Paulo";
  const fmt = new Intl.DateTimeFormat("en-CA", {
    timeZone: tz,
    weekday: "short",
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    hour12: false,
  });
  const parts = Object.fromEntries(fmt.formatToParts(now).map((p) => [p.type, p.value]));
  const stamp = `${parts.year}-${parts.month}-${parts.day} (${parts.weekday}), local ${parts.hour}:${parts.minute} ${tz}`;
  return `[context: today is ${stamp}]\n\n${message}`;
}

/** The runner interface (ADR-049 §4.2): what an implementation does for
 *  one started session. Start and readiness are `Runner.start`; prompt
 *  typing is `submit` (the chat engine then follows the transcript itself)
 *  or `ask`, which also waits for the turn end and reads the result;
 *  stopping is `close`. Mirror of core's `runner::AgentRun`. */
export interface AgentRun {
  readonly runner: RunnerId;
  readonly sessionId: string;
  submit(payload: string, opts: { marker: string }): Promise<SubmitResult>;
  ask(message: string, opts?: AskOptions): Promise<string>;
  isAlive(): Promise<boolean>;
  close(): Promise<void>;
}

/** The options of a session start: every caller names the runner and the
 *  model (`undefined` = the program's configured default), so a caller's
 *  choice is visible in its start options (ADR-049 §4.2). */
export type StartOptions = SpawnOptions & { runner: RunnerId; model: string | undefined };

/** One runner: starts a session and returns it once it can take its first
 *  prompt, or throws a StartError with the window closed. */
export interface Runner {
  readonly id: RunnerId;
  start(opts: StartOptions): Promise<Session>;
}

/** A live tmux-hosted claude session: the Claude Code implementation of
 *  the runner interface. */
export class Session implements AgentRun {
  readonly runner: RunnerId = "claude-code";
  constructor(
    public readonly sessionId: string,
    // Not readonly: `respawnOnFallback` relaunches the window and repoints
    // this at the new one.
    public tmuxTarget: string,
    public readonly transcriptPath: string,
    private cursor: number,
    // Run-log bookkeeping (ADR-016); set when spawned with an agentLabel.
    private readonly workspaceRoot: string = "",
    private readonly agentLabel?: string,
    private readonly runId: string = "",
    // The config this session was spawned with, kept so `ask` can relaunch
    // on the fallback model without the caller's help.
    private readonly spawnOpts?: SpawnOptions,
  ) {}

  /** Start a session in the runner `opts.runner` names (default Claude
   *  Code) and return it once it can take its first prompt. A failed start
   *  throws a StartError (start_screens.ts) and leaves no window behind. */
  static async spawn(opts: StartOptions): Promise<Session> {
    const id = opts.runner;
    const runner = RUNNERS[id];
    if (!runner) throw new Error(`unknown session runner: ${JSON.stringify(id)}`);
    return runner.start(opts);
  }

  /** The Claude Code runner's start + readiness. */
  static async startClaudeCode(opts: StartOptions): Promise<Session> {
    const resuming = !!opts.resumeSessionId;
    const sessionId = opts.resumeSessionId ?? randomUUID();
    const windowName = opts.windowName ?? sessionId.slice(0, 8);

    await ensureTmuxSession(opts.tmuxSession);

    // Launch with the configured/default model first; if it boots into a
    // fatal model-unavailable banner, retry ONCE with the fallback model
    // (fable-5 incident 2026-06-13: a bad default left sessions hung at the
    // error banner for the full timeout — the banner isn't an assistant
    // turn, so transcript-tailing never sees it). Both attempts kill their
    // window on any failure so retries can't leak windows.
    let target = await launchWindow(opts, sessionId, resuming, windowName, undefined);
    if (target === null) {
      const fb = fallbackModel(opts.workspaceRoot);
      if (fb === null) {
        throw new Error(
          "session spawn: the configured/default model is unavailable and no fallback model is set " +
            "([models] claude_code_fallback in nucleus.toml)",
        );
      }
      console.error(
        `whatsapp: session spawn — configured/default model unavailable, retrying with fallback ${fb}`,
      );
      target = await launchWindow(opts, sessionId, resuming, windowName, fb);
      if (target === null) {
        throw new Error(
          `session spawn: both the configured/default model and the fallback model ${fb} are ` +
            `unavailable (set [models] claude_code_fallback to a model you can use)`,
        );
      }
    }

    const transcriptPath = transcriptPathFor(opts.workspaceRoot, sessionId);
    // CRITICAL: when --resume'ing, the transcript file already has all the
    // prior turns. If we start reading from offset 0, waitForAssistant
    // sees them as "current" content, marks haveAssistant=true on the
    // first poll, then triggers the quiescent extractor after 3s of
    // (silent) new-bytes-waiting — pulling the LAST historical assistant
    // text instead of the response to the current ask. Pin the cursor to
    // the file's current size at spawn time so we only ever consider
    // content appended AFTER this Session was created.
    let initialCursor = 0;
    if (resuming) {
      try {
        const stat = await fs.stat(transcriptPath);
        initialCursor = stat.size;
      } catch {
        // No transcript file yet (rare on resume but possible).
      }
    }

    // Run-log: append an in-flight row so the transcript is recoverable
    // after the window is killed (ADR-016). Best-effort.
    const runId = randomUUID();
    if (opts.agentLabel) {
      await runlog
        .recordStart(opts.workspaceRoot, {
          run_id: runId,
          agent: opts.agentLabel,
          session_id: sessionId,
          started_session: !resuming,
          transcript_path: transcriptPath,
          tmux_target: target,
          started_at: new Date().toISOString(),
          ended_at: null,
          ok: null,
        })
        .catch(() => {});
    }

    return new Session(
      sessionId,
      target,
      transcriptPath,
      initialCursor,
      opts.workspaceRoot,
      opts.agentLabel,
      runId,
      opts,
    );
  }

  async ask(message: string, opts: AskOptions = {}): Promise<string> {
    checkPromptSize(message);
    const reply = await this.askOnce(message, opts);
    const kind = classifyInfraReply(reply);
    if (kind === null) return reply;
    // The session booted clean and died at INFERENCE time, so launchWindow's
    // boot-pane check saw nothing wrong and the banner arrived as the turn's
    // reply. Callers then posted it as content: on 2026-08-24 one fire sent
    // "issue with the selected model (<model id>)" and another sent an
    // ENOTFOUND, each in place of the report it owed the operator.
    //
    // Fix what can be fixed, re-ask once, and never return the banner.
    const what = INFRA_ERROR_DESCRIPTION[kind];
    if (kind === "not-logged-in") {
      // Retrying can't mint credentials. Fail now so the caller alerts
      // instead of burning a second turn.
      throw new Error(`ask: ${what} — no reply was produced (log the CLI back in)`);
    }
    if (kind === "usage-limit" || kind === "no-turn") {
      // Neither recovers on a re-ask this turn: the quota only refills with
      // time, and the phantom means the session couldn't run the prompt at
      // all. Fail so the caller surfaces it, never the banner/phantom.
      throw new Error(`ask: ${what} — no reply was produced`);
    }
    if (kind === "model-unavailable") {
      const fb = this.fallback();
      if (fb === null) {
        throw new Error(`ask: ${what} — no reply was produced, and no fallback model is set ([models] claude_code_fallback)`);
      }
      console.error(`whatsapp: ${what} — relaunching on fallback ${fb} and re-asking once`);
      await this.respawnOnFallback(fb);
    } else {
      // Transient. The window is fine — wait for the far side to recover and
      // re-ask in place.
      console.error(`whatsapp: ${what} — waiting ${API_ERROR_RETRY_DELAY_MS}ms and re-asking once`);
      await new Promise((r) => setTimeout(r, API_ERROR_RETRY_DELAY_MS));
    }
    const retry = await this.askOnce(message, opts);
    const again = classifyInfraReply(retry);
    if (again !== null) {
      // Never return the banner as content. A thrown error routes the caller
      // into its ⚠️ alert path, which says something useful.
      throw new Error(
        `ask: ${INFRA_ERROR_DESCRIPTION[again]} — still failing after one retry, so this turn ` +
          `produced no content`,
      );
    }
    return retry;
  }

  /** The fallback model for this session's workspace (`fallbackModel`). */
  fallback(): string | null {
    return fallbackModel(this.workspaceRoot);
  }

  /** Kill this session's window and relaunch it on `model`, resuming the same
   *  session id so the chat keeps its history. Only `ask`'s model-failure
   *  path calls this. Mirrors core's respawn_on_fallback. */
  async respawnOnFallback(model: string): Promise<void> {
    if (!this.spawnOpts) {
      throw new Error("respawn: session has no spawn options (constructed directly?)");
    }
    await tmux(["kill-window", "-t", this.tmuxTarget]).catch(() => {});
    const windowName = this.spawnOpts.windowName ?? this.sessionId.slice(0, 8);
    // --resume on the same id: the transcript already holds the
    // conversation, including the turn that just failed.
    const target = await launchWindow(
      this.spawnOpts,
      this.sessionId,
      true,
      windowName,
      model,
    );
    if (target === null) {
      throw new Error(`respawn: fallback model ${model} is unavailable at boot too`);
    }
    this.tmuxTarget = target;
    // Same reason as spawn's resuming branch — pin past the existing
    // transcript so the retry can't read the failed turn back as its reply.
    try {
      const stat = await fs.stat(this.transcriptPath);
      this.cursor = stat.size;
    } catch {
      // best-effort; cursor stays
    }
  }

  /** One send-and-wait round trip. `ask` wraps this with the model-failure
   *  retry; nothing else should call it. */
  private async askOnce(message: string, opts: AskOptions = {}): Promise<string> {
    const ask = { ...DEFAULT_ASK, ...opts };
    // Settle before snapshotting the cursor. Anything written between spawn
    // (or the previous turn) and now is not an answer to THIS message.
    const settled = await waitForTranscriptQuiet(this.transcriptPath, ask.quiescentMs);
    if (settled !== null && settled > this.cursor) this.cursor = settled;
    const fromOffset = this.cursor;
    // Package S3: a prompt takes a permit with maximum 0 (this node is
    // primary now); a refusal throws SendGateWaits before anything is typed.
    await requirePermit(this.spawnOpts?.workspaceRoot ?? this.workspaceRoot, 0);
    try {
      await submitInput(this.tmuxTarget, withDatePreamble(message), {
        transcriptPath: this.transcriptPath,
      });
    } catch (e) {
      if (e instanceof WedgedInputError) {
        // The TUI stopped accepting submits (2026-07-18: operator DMs piled
        // up typed-but-unsent, invisibly). A wedged window is unrecoverable
        // from outside — kill it so isAlive() fails and the pool respawns
        // with --resume, and rethrow so the caller knows THIS turn was lost
        // instead of timing out against a black hole.
        await this.close().catch(() => {});
      }
      throw e;
    }
    const reply = await waitForAssistant(
      this.transcriptPath,
      fromOffset,
      ask.maxWaitMs,
      ask.quiescentMs,
      ask.awaitTurnComplete,
    );
    try {
      const stat = await fs.stat(this.transcriptPath);
      this.cursor = stat.size;
    } catch {
      // best-effort; cursor stays
    }
    return reply;
  }

  /** Type `payload` into the session and submit it, verified against the
   *  transcript, without waiting for a reply. The chat engine (ADR-033)
   *  follows the transcript itself. `marker` is a string unique to this
   *  payload; the submit counts as landed only when a transcript record
   *  carries it. Kills the window on a wedged input, like `ask`. Refuses a
   *  payload over MAX_TYPED_INPUT_BYTES before typing. Returns how the
   *  harness recorded the input (a pasted prompt is logged by submitInput;
   *  the caller records it). */
  async submit(payload: string, opts: { marker: string }): Promise<SubmitResult> {
    // Package S3: the prompt's permit (maximum 0), as in askOnce.
    await requirePermit(this.spawnOpts?.workspaceRoot ?? this.workspaceRoot, 0);
    try {
      return await submitInput(this.tmuxTarget, payload, {
        transcriptPath: this.transcriptPath,
        marker: opts.marker,
      });
    } catch (e) {
      if (e instanceof WedgedInputError) await this.close().catch(() => {});
      throw e;
    }
  }

  /** Send one key to the window (the engine interrupts a turn that passed
   *  its safety ceiling with Escape). */
  async sendKey(key: string): Promise<void> {
    await tmux(["send-keys", "-t", this.tmuxTarget, key]);
  }

  /** Current pane text (the engine checks it for a permission prompt). */
  async capturePane(): Promise<string> {
    const { stdout } = await tmux(["capture-pane", "-t", this.tmuxTarget, "-p"]).catch(() => ({
      stdout: "",
      stderr: "",
    }));
    return stdout;
  }

  /** True while the underlying tmux window still exists. A window can die
   *  without the pool noticing (claude crash, manual kill, `claude update`
   *  swapping the binary, operator cleanup) — callers must check before
   *  reusing a pooled session instead of timing out against a ghost.
   *
   *  The check lists every window id on the server and looks for this one.
   *  `display-message -t <missing id>` cannot be used: tmux 3.7 exits 0 for a
   *  window that no longer exists, so a killed window read as alive and the
   *  DM engine typed every message into it without respawning (2026-11-07). */
  async isAlive(): Promise<boolean> {
    return windowExists(this.tmuxTarget);
  }

  async close(): Promise<void> {
    // Finalize the run-log row (ok = closed cleanly; crashed runs leave
    // ended_at null). Best-effort. See the Rust counterpart in close().
    if (this.agentLabel) {
      await runlog
        .recordEnd(this.workspaceRoot, this.agentLabel, this.runId, true)
        .catch(() => {});
    }
    await tmux(["kill-window", "-t", this.tmuxTarget]).catch(() => {});
  }
}

/** The runners, by id. One implementation in the bot. */
export const RUNNERS: Record<RunnerId, Runner> = {
  "claude-code": { id: "claude-code", start: (opts) => Session.startClaudeCode(opts) },
};

// ---- internals ----

/** Claude Code's directory name for a working directory: every character
 *  that is not an ASCII letter or digit becomes `-` (mirrors
 *  `project_dir_name` in core/src/claude_session.rs). */
export function projectDirName(dir: string): string {
  return dir.replace(/[^A-Za-z0-9]/g, "-");
}

export function transcriptPathFor(workspaceRoot: string, sessionId: string): string {
  const encoded = projectDirName(workspaceRoot);
  // ~/.claude, or a test instance's own configuration folder (ADR-049
  // package 2, instance.ts claudeHome).
  return path.join(claudeHome(workspaceRoot), "projects", encoded, `${sessionId}.jsonl`);
}

/** The variables that identify a Nucleus session (core proc_tree::SESSION_VARS). */
export const SESSION_VARS = [
  "NUCLEUS_SESSION",
  "NUCLEUS_AGENT",
  "NUCLEUS_TASK_SCOPE",
  "NUCLEUS_TASK_WORKER",
  "NUCLEUS_NODE_WORKER",
  "CLAUDE_CODE_SESSION_ID",
];

async function ensureTmuxSession(name: string): Promise<void> {
  const account = accountName();
  let exists = false;
  try {
    await execAsync(`tmux has-session -t ${shellQuote(name)}`);
    exists = true;
  } catch {
    // not there
  }
  if (!exists) {
    try {
      // The server a new session may start inherits this environment and
      // passes it to every window it opens; it must not carry a session's
      // identity (proc_tree.ts). It does carry USER and LOGNAME (Rule 5),
      // from the account database when this process lacks them.
      const env = { ...process.env, ...missingAccountVars((k) => process.env[k], account) };
      for (const k of SESSION_VARS) delete env[k];
      await execAsync(`tmux new-session -d -s ${shellQuote(name)}`, { env });
    } catch (e) {
      // Two spawns that start together both see "no session" and both run
      // new-session; the second fails with "duplicate session" (seen with two
      // jobs at once, nucleus-whatsapp-jobs). The session exists either way.
      if (!String((e as Error).message).includes("duplicate session")) throw e;
    }
  }
  await ensureTmuxAccountEnv([], account);
}

/** A tmux server keeps the environment it started with: a server that an
 *  earlier process without USER started gives every later window no USER
 *  (seen on a real machine). Set the missing account variables in the
 *  server's global environment so this and every later window carry them.
 *  `server`: extra tmux arguments that select the server (none: default).
 *  Best-effort. Mirror of core's ensure_tmux_account_env. */
export async function ensureTmuxAccountEnv(server: string[], account: string | null): Promise<void> {
  let listing: string;
  try {
    listing = (await tmux([...server, "show-environment", "-g"])).stdout;
  } catch {
    return;
  }
  for (const [k, v] of Object.entries(missingInTmuxListing(listing, account))) {
    console.error(`whatsapp: tmux server lacks ${k}; setting it from the account database`);
    await tmux([...server, "set-environment", "-g", k, v]).catch(() => {});
  }
}

/** The Claude Code runner's fallback model for sessions of the workspace at
 *  `workspaceRoot` (fable-5 incident 2026-06-13): `[models]
 *  claude_code_fallback`, read through `nucleus models fallback` (review
 *  C2-02), which reports the model only when the whole table passes every
 *  rule of core's `models` (the no-training record included). The bot never
 *  parses `[models]` itself, so there is one implementation of the rules.
 *  The answer is kept until nucleus.toml changes (its size or mtime). null:
 *  no fallback retry (no binary, a refused table with its named refusal
 *  logged, no key). */
export function fallbackModel(workspaceRoot: string, nucleusBin: string | null = findNucleusBinIn(workspaceRoot)): string | null {
  let stamp = "absent";
  try {
    const st = statSync(path.join(workspaceRoot, "nucleus.toml"));
    stamp = `${st.size}:${st.mtimeMs}`;
  } catch {
    // No file: the binary reports no fallback.
  }
  const key = `${workspaceRoot}\u0000${nucleusBin ?? ""}\u0000${stamp}`;
  const cached = fallbackCache.get(key);
  if (cached !== undefined && (cached.answered || Date.now() - cached.at < FALLBACK_RETRY_MS)) return cached.value;
  const r = readFallback(workspaceRoot, nucleusBin);
  // Only an answer of the command (a refusal included) is kept until
  // nucleus.toml changes; a failed command is tried again after
  // FALLBACK_RETRY_MS (review C2F-03).
  fallbackCache.set(key, { value: r.value, answered: r.answered, at: Date.now() });
  return r.value;
}

/** How long a failed `nucleus models fallback` is not run again. */
export const FALLBACK_RETRY_MS = 60_000;

const fallbackCache = new Map<string, { value: string | null; answered: boolean; at: number }>();

function findNucleusBinIn(workspaceRoot: string): string | null {
  for (const p of ["target/release/nucleus", "target/debug/nucleus"]) {
    const full = path.join(workspaceRoot, p);
    try {
      if (statSync(full).isFile()) return full;
    } catch {
      // try the next
    }
  }
  return null;
}

function readFallback(workspaceRoot: string, nucleusBin: string | null): { value: string | null; answered: boolean } {
  if (!nucleusBin) {
    console.error("whatsapp: no fallback model: the nucleus binary is not built (target/release/nucleus)");
    return { value: null, answered: false };
  }
  const r = spawnSync(nucleusBin, ["models", "fallback"], { cwd: workspaceRoot, env:workspaceChildEnv(workspaceRoot), encoding: "utf8", timeout: 15_000 });
  if (r.error || r.status !== 0) {
    console.error(`whatsapp: no fallback model: nucleus models fallback failed (${r.error?.message ?? `exit ${r.status}`})`);
    return { value: null, answered: false };
  }
  try {
    const v = JSON.parse(r.stdout.trim()) as { fallback?: unknown; refused?: unknown };
    if (typeof v.refused === "string") {
      console.error(`whatsapp: no fallback model: the table of models is refused: ${v.refused}`);
      return { value: null, answered: true };
    }
    return { value: typeof v.fallback === "string" && v.fallback.trim() !== "" ? v.fallback : null, answered: true };
  } catch {
    console.error("whatsapp: no fallback model: nucleus models fallback printed no JSON");
    return { value: null, answered: false };
  }
}

/** True if the pane shows a fatal model-unavailable banner — booted but
 *  can't serve inference, so it would hang at ask time. Claude Code's own
 *  error strings; checked only pre-first-ask so content can't false-trip. */
export function paneShowsModelError(pane: string): boolean {
  return (
    pane.includes("is currently unavailable") ||
    pane.includes("issue with the selected model") ||
    pane.includes("you may not have access to it")
  );
}

/** Upper bound on a reply that `classifyInfraReply` will judge. The banners
 *  are one or two sentences; a longer reply is a real answer that happens to
 *  discuss models or API errors, so it must not read as a failure. */
export const INFRA_ERROR_REPLY_MAX_LEN = 400;

/** How long to wait before re-asking after an API error. 529 Overloaded and
 *  the DNS failures clear on their own, but not instantly. */
const API_ERROR_RETRY_DELAY_MS = 10_000;

/** An `ask` reply that is infrastructure failing, not an answer. */
export type InfraError =
  | "model-unavailable"
  | "api"
  | "not-logged-in"
  | "usage-limit"
  | "no-turn";

const INFRA_ERROR_DESCRIPTION: Record<InfraError, string> = {
  "model-unavailable": "the model cannot serve inference",
  api: "the API is unreachable or overloaded",
  "not-logged-in": "the claude CLI is not logged in",
  "usage-limit": "the account hit its usage limit",
  "no-turn": "the session produced no real reply",
};

/** True if `reply` is the CLI's one-line usage/session-limit banner (Max
 *  subscription cap) rather than an answer. Requires a limit noun AND a
 *  banner verb on a single line, so a multi-line report mentioning a limit
 *  keeps its newlines and still delivers. Mirrors core's
 *  is_usage_limit_banner. */
function isUsageLimitBanner(reply: string): boolean {
  if (reply.includes("\n")) return false;
  const lc = reply.toLowerCase();
  return (
    (lc.includes("usage limit") || lc.includes("session limit")) &&
    (lc.includes("hit your") || lc.includes("reached") || lc.includes("resets"))
  );
}

/** True if `reply` is the "No response requested." phantom — a session that
 *  yielded no genuine assistant turn. Single line, exact modulo trailing
 *  punctuation. Mirrors core's is_no_turn_phantom. */
function isNoTurnPhantom(reply: string): boolean {
  if (reply.includes("\n")) return false;
  return reply.replace(/[.\s]+$/, "").toLowerCase() === "no response requested";
}

/** Classify an `ask` reply that is infrastructure failing rather than an
 *  answer, or null when it's real content.
 *
 *  The spawn-time pane check can't catch any of these: the session boots into
 *  a normal TUI and only fails when it has to serve inference, so the banner
 *  arrives as the turn's "reply" and gets delivered as content. Three fires
 *  did exactly that on 2026-08-24 — a fable-5 model banner and an ENOTFOUND
 *  both reached the operator's WhatsApp in place of the report they owed.
 *
 *  Mirrors core's classify_infra_reply — deliberately narrow, so a session
 *  explaining the incident can't retry itself. */
export function classifyInfraReply(reply: string): InfraError | null {
  const trimmed = reply.trim();
  if (trimmed.length > INFRA_ERROR_REPLY_MAX_LEN) return null;
  // Order matters: an expired login is fatal, so it must not be mistaken for
  // a transient API error and retried.
  if (trimmed.includes("Please run /login")) return "not-logged-in";
  if (paneShowsModelError(trimmed)) return "model-unavailable";
  // Usage limit and the phantom turn are fatal-for-this-turn: no in-turn
  // retry recovers them, so classify them before the transient API case.
  if (isUsageLimitBanner(trimmed)) return "usage-limit";
  if (isNoTurnPhantom(trimmed)) return "no-turn";
  if (trimmed.includes("API Error")) return "api";
  return null;
}

/** Directory holding the operator-private skill tree
 *  (`<dir>/.claude/skills/<name>/`). Gitignored; Claude Code only loads
 *  skills from it when the dir is passed with `--add-dir`. */
export const PRIVATE_SKILLS_DIR = ".nucleus";

/** The `--add-dir` list for a spawn: the caller's `addDirs`, then
 *  `<workspaceRoot>/.nucleus` when that directory exists and is not already
 *  listed. Mirrors core's `build_claude_args`. */
export function addDirsWithPrivateSkills(
  workspaceRoot: string,
  addDirs: readonly string[] | undefined,
): string[] {
  const dirs = [...(addDirs ?? [])];
  const privateDir = path.join(workspaceRoot, PRIVATE_SKILLS_DIR);
  const resolved = path.resolve(privateDir);
  if (dirs.some((d) => path.resolve(d) === resolved)) return dirs;
  let isDir = false;
  try {
    isDir = statSync(privateDir).isDirectory();
  } catch {
    isDir = false;
  }
  if (isDir) dirs.push(privateDir);
  return dirs;
}

/** The `claude` arguments of a session: every spawn and resume builds them
 *  here. Throws when the sandbox settings cannot be produced. */
export function buildClaudeArgs(
  opts: SpawnOptions,
  sessionId: string,
  resuming: boolean,
  modelOverride: string | undefined,
): string[] {
  const args: string[] = resuming
    ? ["--resume", sessionId]
    : ["--session-id", sessionId];
  // The session's model parameter (ADR-049 package "runner"), replaced by
  // the fallback model on the fallback retry. Every caller passes none
  // today, so normal spawns pass no --model and inherit the operator's
  // configured/default model.
  const model = modelOverride ?? opts.model;
  if (model) args.push("--model", model);
  if (opts.permissionMode) args.push("--permission-mode", opts.permissionMode);
  if (opts.appendSystemPrompt) args.push("--append-system-prompt", opts.appendSystemPrompt);
  // ADR-041 layer 2: off while `[sandbox] enabled` is false; throws (no
  // window is created) when it is on and the settings cannot be produced.
  // ADR-049 C4: the binary's answer also carries Nucleus's status line, the
  // skill-use hook and the file-tool deny rules when the session cannot
  // write that binary (sandbox.ts; built by the Rust side).
  args.push("--settings", sandboxSettings(opts.workspaceRoot, opts.sandboxProfile ?? "agentic"));
  for (const d of addDirsWithPrivateSkills(opts.workspaceRoot, opts.addDirs)) {
    args.push("--add-dir", d);
  }
  // ADR-049 §6 step 2: in a test instance every session starts without the
  // Claude login's connector tools. Added here, where every session's
  // arguments are built, so no caller can leave it out.
  const disallowed = sessionDenyRules(opts.disallowedTools, opts.workspaceRoot);
  if (disallowed.length) {
    args.push("--disallowed-tools", disallowed.join(" "));
  }
  // ADR-049 package 2: a test instance's allow list holds no MCP tool.
  const allowed = sessionAllowedTools(opts.allowedTools, sessionTestRoot(opts.workspaceRoot) !== null);
  if (allowed.length) {
    args.push("--allowed-tools", allowed.join(" "));
  }
  return args;
}

/** The start environment of a session's `claude` process (launchWindow),
 *  with USER and LOGNAME from the account database when this process lacks
 *  them (CLAUDE.md Rule 5). */
export function launchEnv(opts: SpawnOptions): Record<string, string> {
  return launchEnvWith(opts, missingAccountVars((k) => process.env[k], accountName()));
}

/** launchEnv with the account variables this process lacks given: added
 *  after everything else, never over a variable the caller set. */
export function launchEnvWith(opts: SpawnOptions, account: Record<string, string>): Record<string, string> {
  const env = launchEnvBase(opts);
  for (const [k, v] of Object.entries(account)) if (env[k] === undefined) env[k] = v;
  return env;
}

/** The account variables a session needs. */
export const ACCOUNT_VARS = ["USER", "LOGNAME"] as const;

/** The login name of this process's user id from the account database
 *  (`os.userInfo()` reads getpwuid_r, not the environment); null when the
 *  database has no entry. */
export function accountName(): string | null {
  try {
    const name = os.userInfo().username;
    return name ? name : null;
  } catch {
    return null;
  }
}

/** The account variables `lookup` lacks (unset or empty), each with the
 *  account name. Mirror of core's runner::account::missing_account_vars. */
export function missingAccountVars(
  lookup: (k: string) => string | undefined,
  account: string | null,
): Record<string, string> {
  const out: Record<string, string> = {};
  if (!account) return out;
  for (const v of ACCOUNT_VARS) {
    const cur = lookup(v);
    if (cur === undefined || cur === "") out[v] = account;
  }
  return out;
}

/** The account variables missing from a tmux server's global environment
 *  (`tmux show-environment -g` output; `-NAME` marks a removed one). */
export function missingInTmuxListing(listing: string, account: string | null): Record<string, string> {
  return missingAccountVars((k) => {
    for (const l of listing.split("\n")) if (l.startsWith(`${k}=`)) return l.slice(k.length + 1);
    return undefined;
  }, account);
}

function launchEnvBase(opts: SpawnOptions): Record<string, string> {
  const env: Record<string, string> = { ...(opts.env ?? {}) };
  if (opts.agentLabel && env.NUCLEUS_AGENT === undefined) env.NUCLEUS_AGENT = opts.agentLabel;
  // Every Nucleus session is marked in its `claude` start environment,
  // which its tool commands cannot change (proc_tree.ts).
  if (env.NUCLEUS_SESSION === undefined) env.NUCLEUS_SESSION = opts.sessionKind ?? "agent";
  // ADR-049 package 2: a test instance's own Claude folder, replacing a
  // caller's value; a live session's environment is not touched.
  Object.assign(env, sessionConfigEnv(opts.workspaceRoot));
  // Review of the first real run: a Nucleus session never updates the shared
  // program mid-run (Claude Code's documented switch; mirror of core's
  // NO_AUTO_UPDATE).
  env.DISABLE_AUTOUPDATER = "1";
  return env;
}

/** ADR-049 package 2: `{ CLAUDE_CONFIG_DIR }` for a test instance's session
 *  (the folder created, mode 0700); `{}` for a live one. */
export function sessionConfigEnv(workspaceRoot: string): Record<string, string> {
  const dir = claudeConfigDir(workspaceRoot);
  if (dir === null) {
    if (!readSettings(workspaceRoot)?.enabled) return {};
    // Pin the same path the Rust settings command checked, independently
    // of a previously started tmux server's environment.
    return { CLAUDE_CONFIG_DIR: process.env.CLAUDE_CONFIG_DIR || path.join(os.homedir(), ".claude") };
  }
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  return { CLAUDE_CONFIG_DIR: dir };
}

/** Create one tmux window running claude, dismiss the trust prompt, wait for
 *  the TUI, and check for a fatal model-unavailable banner. Returns the
 *  window target, or null if the model is unavailable (window killed so the
 *  caller can retry with the fallback). Throws on hard spawn failure
 *  (window killed). `modelOverride` passes --model; undefined uses the
 *  configured/default model. */
function swarmClaudeProgram(): string {
  const program = (process.env.PATH ?? "").split(path.delimiter).filter(path.isAbsolute)
    .map(dir => path.join(dir, "claude")).find(candidate => {
      try {
        accessSync(candidate, constants.X_OK);
        return statSync(candidate).isFile();
      } catch { return false; }
    });
  if (!program) throw new Error("swarm-session-sandbox-version: cannot resolve Claude Code");
  const bin = realpathSync(program);
  const version = spawnSync(bin, ["--version"], { encoding: "utf8", timeout: 5_000 });
  const match = /^(\d+)\.(\d+)\.(\d+)(?:\s|$)/.exec(version.stdout?.trim() ?? "");
  const [major, minor, patch] = match?.slice(1).map(Number) ?? [];
  if (version.status !== 0 || !(major > 2 || (major === 2 && (minor > 1 || (minor === 1 && patch >= 295))))) {
    throw new Error("swarm-session-sandbox-version: Claude Code 2.1.295 or later is required");
  }
  return bin;
}

async function launchWindow(
  opts: SpawnOptions,
  sessionId: string,
  resuming: boolean,
  windowName: string,
  modelOverride: string | undefined,
): Promise<string | null> {
  const env = launchEnv(opts);
  // Package S3: the start is an outward act (the program then reaches its
  // provider from its own process); the permit covers the window's
  // creation, which gets SESSION_START_MAX_MS. A refusal throws
  // SendGateWaits before any window exists.
  const initial = await requirePermit(opts.workspaceRoot, SESSION_START_MAX_MS);
  let bin = "claude";
  let permit = initial;
  if (readSettings(opts.workspaceRoot)?.enabled) {
    initial.release();
    bin = swarmClaudeProgram();
    permit = await requirePermit(opts.workspaceRoot, SESSION_START_MAX_MS);
  }
  // Target the window by its server-unique id (`@N`), never by
  // `session:name` — stale windows share chat-key names and tmux refuses
  // ambiguous matches (2026-06-11 DM outage). The name is cosmetic.
  const { stdout: windowIdRaw } = await Promise.race([
    tmux(viaLaunchFile(newWindowArgs(opts, sessionId, resuming, windowName, modelOverride, env, bin), opts.workspaceRoot, sessionId)),
    new Promise<never>((_, reject) => setTimeout(() => reject(new Error("tmux new-window did not return within the session start's limit")), permit.maxMs).unref()),
  ]);
  const target = windowIdRaw.trim();
  if (!/^@\d+$/.test(target)) {
    throw new Error(`tmux new-window returned unexpected window id: ${JSON.stringify(target)}`);
  }

  try {
    // Once a ready input prompt was seen, no start-screen rule is evaluated
    // again (start_screens.ts).
    const ready = await dismissTrustPrompt(target, 5_000);
    if (!ready) await waitForTuiReady(target, opts.readyTimeoutMs ?? 20_000);
    // Extra beat for cursor positioning — also lets the model-unavailable
    // banner finish rendering before we check.
    await sleep(500);
    // The first session in a configuration folder in auto mode gets a
    // one-time notice appended after its start; a prompt typed while it
    // renders was lost (test-instance fourth run). Wait it out, bounded.
    if (autoModeNoticePossible(opts.permissionMode, readClaudeJson(env))) {
      await waitOutAutoModeNotice(target, AUTO_NOTICE_APPEAR_MS, AUTO_NOTICE_SETTLE_MS, AUTO_NOTICE_MAX_MS);
    }
  } catch (e) {
    // Stuck on an undismissable or failing screen — kill so no prompt is
    // typed into it and the next retry doesn't leak an orphan.
    await tmux(["kill-window", "-t", target]).catch(() => {});
    throw e;
  }

  const { stdout: pane } = await tmux(["capture-pane", "-t", target, "-p"]).catch(() => ({
    stdout: "",
    stderr: "",
  }));
  if (paneShowsModelError(pane)) {
    await tmux(["kill-window", "-t", target]).catch(() => {});
    return null;
  }
  return target;
}

/** The `tmux new-window` arguments that start `claude` for a session:
 *  `cd <root> && env <vars> claude <args>`. */
export function newWindowArgs(
  opts: SpawnOptions,
  sessionId: string,
  resuming: boolean,
  windowName: string,
  modelOverride: string | undefined,
  env: Record<string, string>,
  bin = "claude",
): string[] {
  const args = buildClaudeArgs(opts, sessionId, resuming, modelOverride);
  // A tmux server retains its start environment. An imported URL must not
  // escape into sessions and become an apparent explicit override in their
  // later send/ack/policy children. Caller-supplied session values still win.
  const inherited=workspaceChildEnv(opts.workspaceRoot);
  const clean=process.env.NUCLEUS_DECIDER_URL!==undefined&&inherited.NUCLEUS_DECIDER_URL===undefined&&env.NUCLEUS_DECIDER_URL===undefined?"env -u NUCLEUS_DECIDER_URL ":"";
  const inner = `cd ${shellQuote(opts.workspaceRoot)} && ${envPrefix(env)}${clean}${bin === "claude" ? bin : shellQuote(bin)} ${args.map(shellQuote).join(" ")}`;
  return ["new-window", "-t", opts.tmuxSession, "-n", windowName, "-P", "-F", "#{window_id}", inner];
}

/** tmux refuses a command longer than its message limit ("command too
 *  long", seen at about 24 000 bytes on 2026-12-05: no DM session could
 *  start). A long start command is written to a private file under
 *  `memory/session-launch/` and the window runs that file instead; a short
 *  one is passed unchanged. */
export const LAUNCH_FILE_THRESHOLD = 8_000;
export function viaLaunchFile(args: string[], workspaceRoot: string, sessionId: string): string[] {
  const inner = args[args.length - 1];
  if (Buffer.byteLength(inner, "utf8") <= LAUNCH_FILE_THRESHOLD) return args;
  const dir = path.join(workspaceRoot, "memory", "session-launch");
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const file = path.join(dir, `${sessionId.replace(/[^A-Za-z0-9_-]/g, "_")}.sh`);
  writeFileSync(file, `${inner}\n`, { mode: 0o600 });
  return [...args.slice(0, -1), `exec sh ${shellQuote(file)}`];
}

/** The session's `.claude.json` text ($CLAUDE_CONFIG_DIR/.claude.json with
 *  the session's or this process's CLAUDE_CONFIG_DIR, else ~/.claude.json),
 *  or null when unreadable. Read only. */
function readClaudeJson(env: Record<string, string>): string | null {
  const dir = env.CLAUDE_CONFIG_DIR || process.env.CLAUDE_CONFIG_DIR;
  const file = dir ? path.join(dir, ".claude.json") : path.join(os.homedir(), ".claude.json");
  try {
    return readFileSync(file, "utf8");
  } catch {
    return null;
  }
}

/** How long the start waits for the auto-mode notice after the prompt
 *  showed (Claude Code 2.1.327 appends it 800 ms after its screen starts),
 *  how long the screen must then stay unchanged, and the whole bound. */
const AUTO_NOTICE_APPEAR_MS = 8_000;
const AUTO_NOTICE_SETTLE_MS = 1_000;
const AUTO_NOTICE_MAX_MS = 15_000;

/** Wait until the one-time auto-mode notice has rendered and the screen has
 *  been unchanged for `settleMs` (true), or the notice did not appear within
 *  `appearMs` (false). Ends at `maxMs` in any case. The start has already
 *  seen a ready input prompt, so no failure rule of the start-screen table
 *  is evaluated here (a resumed conversation on screen can quote their
 *  texts). The notice takes no key; nothing is typed here.
 *  Mirror of core's wait_out_auto_mode_notice. */
export async function waitOutAutoModeNotice(
  target: string,
  appearMs: number,
  settleMs: number,
  maxMs: number,
): Promise<boolean> {
  const start = Date.now();
  let seen = false;
  let last = "";
  let lastChange = Date.now();
  for (;;) {
    const { stdout: pane } = await tmux(["capture-pane", "-t", target, "-p"]).catch(() => ({ stdout: "", stderr: "" }));
    if (pane !== last) {
      last = pane;
      lastChange = Date.now();
    }
    if (!seen && showsAutoModeNotice(last)) {
      seen = true;
      lastChange = Date.now();
    }
    if (seen && Date.now() - lastChange >= settleMs) return true;
    if (!seen && Date.now() - start >= appearMs) return false;
    if (Date.now() - start >= maxMs) return seen;
    await sleep(100);
  }
}

/** True when a window with id `target` (`@N`) exists on the tmux server.
 *  False when it does not, or when no server is running. */
export async function windowExists(target: string): Promise<boolean> {
  try {
    const { stdout } = await tmux(["list-windows", "-a", "-F", "#{window_id}"]);
    return stdout.split("\n").some((line) => line.trim() === target);
  } catch {
    return false;
  }
}

async function tmux(args: string[]): Promise<{ stdout: string; stderr: string }> {
  return new Promise((resolve, reject) => {
    const child = spawn("tmux", args, { stdio: ["ignore", "pipe", "pipe"] });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (d) => (stdout += d.toString()));
    child.stderr.on("data", (d) => (stderr += d.toString()));
    child.on("error", reject);
    child.on("close", (code) => {
      if (code !== 0) {
        reject(new Error(`tmux ${args.join(" ")} exited ${code}: ${stderr.trim()}`));
        return;
      }
      resolve({ stdout, stderr });
    });
  });
}

/** The TUI stopped accepting submits — Enter is being eaten and typed input
 *  accumulates unsent. Callers should kill the window and respawn. */
export class WedgedInputError extends Error {
  constructor(target: string, attempts: number) {
    super(
      `input wedged: submit did not clear after ${attempts} recovery attempts (target ${target})`,
    );
    this.name = "WedgedInputError";
  }
}

/** Typed input (ADR-033), mirror of core's TYPE_CHUNK_BYTES: one
 *  `send-keys -H` call per chunk of up to 128 bytes, 10 ms apart. The TUI
 *  treats one read of more than about 800 bytes as a paste and drops the
 *  head of the text; chunks that arrive while the TUI is busy are read
 *  together, so larger chunks (512 bytes was measured) turn into a paste
 *  under load; typeWithFlowControl waits for each chunk's echo. A 64 KiB
 *  prompt takes about 16 s. */
export const TYPE_CHUNK_BYTES = 128;
const TYPE_CHUNK_PAUSE_MS = 10;
/** Largest prompt typed into a session (core MAX_TYPED_PROMPT_BYTES). */
export const MAX_TYPED_PROMPT_BYTES = 64 * 1024;

/** Largest input typed by any path: a prompt of up to
 *  MAX_TYPED_PROMPT_BYTES plus the date preamble and headers the code adds
 *  (core MAX_TYPED_INPUT_BYTES). submitInput refuses more. */
export const MAX_TYPED_INPUT_BYTES = MAX_TYPED_PROMPT_BYTES + 1024;

/** Refuse a prompt over MAX_TYPED_PROMPT_BYTES with a clear error. */
export function checkPromptSize(prompt: string): void {
  checkSize(prompt, MAX_TYPED_PROMPT_BYTES);
}

/** Refuse typed input over MAX_TYPED_INPUT_BYTES. */
export function checkInputSize(input: string): void {
  checkSize(input, MAX_TYPED_INPUT_BYTES);
}

function checkSize(text: string, limit: number): void {
  const n = Buffer.byteLength(text, "utf8");
  if (n > limit) {
    throw new Error(
      `prompt is ${n} bytes; the limit for a typed prompt is ${limit} bytes. ` +
        "Split the input, or write it to a file and name the file in the prompt",
    );
  }
}

/** Make text safe to type: CRLF/CR → LF, tab → two spaces (Tab is a TUI
 *  key), every other control character dropped (ESC would start an escape
 *  sequence; ESC during a turn interrupts it). Mirror of core's
 *  sanitize_for_typing. */
export function sanitizeForTyping(content: string): string {
  let out = "";
  for (const c of content.replace(/\r\n/g, "\n").replace(/\r/g, "\n")) {
    const code = c.codePointAt(0)!;
    if (c === "\n") out += c;
    else if (c === "\t") out += "  ";
    else if (code < 0x20 || code === 0x7f) continue;
    else out += c;
  }
  return out;
}

/** Split into chunks of at most `maxBytes` UTF-8 bytes, never inside a
 *  character. Mirror of core's type_chunks. */
export function typeChunks(content: string, maxBytes: number): string[] {
  const max = Math.max(4, maxBytes);
  const out: string[] = [];
  let cur = "";
  let curBytes = 0;
  for (const c of content) {
    const n = Buffer.byteLength(c, "utf8");
    if (curBytes + n > max) {
      out.push(cur);
      cur = "";
      curBytes = 0;
    }
    cur += c;
    curBytes += n;
  }
  if (cur) out.push(cur);
  return out;
}

/** The tmux argument lists that type `content` into `target`, one
 *  `send-keys -H` call per chunk; each chunk goes as raw UTF-8 bytes
 *  because `send-keys -l` drops a trailing `;`. Mirror of core's
 *  type_invocations. Pure. */
export function typeInvocations(target: string, content: string): string[][] {
  return typeChunks(content, TYPE_CHUNK_BYTES).map((chunk) => [
    "send-keys",
    "-t",
    target,
    "-H",
    ...[...Buffer.from(chunk, "utf8")].map((b) => b.toString(16).padStart(2, "0")),
  ]);
}

/** Flow control between typed chunks: after a chunk, wait until the pane
 *  shows the tail of the text typed so far, so the next chunk is sent only
 *  after the TUI has read the previous one. Chunks sent into a TUI that is
 *  not reading them accumulate, and one read of more than about 800 bytes
 *  becomes a paste. Mirror of core's TYPE_ECHO_*. */
export const TYPE_ECHO_POLL_MS = 20;
/** Longest wait for one chunk's echo. On this bound the next chunk is sent
 *  anyway and the stall is counted. */
export const TYPE_ECHO_WAIT_MS = 2_000;
/** After this many stalls in one prompt, the rest is typed without waiting
 *  (the pane does not show the typed text, for example because it turned
 *  into a paste), so a 64 KiB prompt cannot take minutes. */
export const TYPE_ECHO_MAX_STALLS = 3;
/** Code points of the typed text the pane must show. */
const TYPE_ECHO_TAIL_CHARS = 16;

/** What `typeWithFlowControl` needs from tmux (a test double implements it). */
export interface TypingIo {
  send(args: string[]): Promise<void>;
  capture(): Promise<string>;
  sleep(ms: number): Promise<void>;
  now(): number;
}

/** How a prompt was typed. */
export interface TypingStats {
  chunks: number;
  /** Chunks whose echo did not appear within TYPE_ECHO_WAIT_MS. */
  stalls: number;
}

/** The last TYPE_ECHO_TAIL_CHARS non-whitespace code points of `typed`,
 *  whitespace removed (the TUI wraps long lines). Empty when `typed` has
 *  none. Pure. */
export function echoTail(typed: string): string {
  const chars = Array.from(squashWs(typed));
  return chars.slice(Math.max(0, chars.length - TYPE_ECHO_TAIL_CHARS)).join("");
}

/** Type `content` into `target` chunk by chunk with flow control. */
export async function typeWithFlowControl(target: string, content: string, io: TypingIo): Promise<TypingStats> {
  const chunks = typeChunks(content, TYPE_CHUNK_BYTES);
  const stats: TypingStats = { chunks: chunks.length, stalls: 0 };
  let typed = "";
  for (let i = 0; i < chunks.length; i++) {
    const chunk = chunks[i];
    await io.send([
      "send-keys",
      "-t",
      target,
      "-H",
      ...[...Buffer.from(chunk, "utf8")].map((b) => b.toString(16).padStart(2, "0")),
    ]);
    typed += chunk;
    await io.sleep(TYPE_CHUNK_PAUSE_MS);
    // The last chunk needs no echo wait: the submit path waits for the
    // draft to be visible and settled.
    if (i === chunks.length - 1 || stats.stalls >= TYPE_ECHO_MAX_STALLS) continue;
    const want = echoTail(typed);
    if (!want) continue;
    const start = io.now();
    for (;;) {
      if (squashWs(await io.capture()).includes(want)) break;
      if (io.now() - start >= TYPE_ECHO_WAIT_MS) {
        stats.stalls += 1;
        break;
      }
      await io.sleep(TYPE_ECHO_POLL_MS);
    }
  }
  return stats;
}

function tmuxTypingIo(target: string): TypingIo {
  return {
    send: async (args) => {
      await tmux(args);
    },
    capture: async () =>
      (await tmux(["capture-pane", "-t", target, "-p"]).catch(() => ({ stdout: "", stderr: "" }))).stdout,
    sleep,
    now: () => Date.now(),
  };
}

/** Type `content` as keyboard input, without pressing Enter. A line feed
 *  inserts a newline in the input box; it does not submit. */
async function typeInto(target: string, content: string): Promise<TypingStats> {
  const stats = await typeWithFlowControl(target, content, tmuxTypingIo(target));
  if (stats.stalls > 0) {
    console.error(
      `whatsapp: typing into ${target}: ${stats.stalls} of ${stats.chunks} chunks were not echoed within ${TYPE_ECHO_WAIT_MS}ms`,
    );
  }
  return stats;
}

/** Remove a multi-line draft without ESC: C-u clears one line, BSpace joins
 *  it to the line above. */
async function clearDraft(target: string, lines: number): Promise<void> {
  for (let i = 0; i <= lines; i++) {
    await tmux(["send-keys", "-t", target, "C-u"]);
    await tmux(["send-keys", "-t", target, "BSpace"]);
  }
}

/** The pane is waiting for a keypress answer (a permission dialog, the
 *  trust prompt, the resume picker) instead of holding a draft. Typing into
 *  it could answer it; Enter picks the highlighted option. Keys on the live
 *  row (the last ❯ row): a numbered option there is a picker. Text that
 *  merely appears in the scrollback (the model asking "Do you want to…?")
 *  does not count. Pure. */
export function paneAwaitingChoice(pane: string): string | null {
  const lines = pane.split("\n");
  let idx = -1;
  for (let i = 0; i < lines.length; i++) if (lines[i].trimStart().startsWith("❯")) idx = i;
  if (idx < 0) return null;
  const live = lines[idx].trimStart().slice(1).trim();
  if (/^\d+\.\s/.test(live)) return `option picker (${live.slice(0, 40)})`;
  const near = lines.slice(Math.max(0, idx - 4), idx + 3).join("\n");
  for (const m of ["trust this folder", "Resume from summary"]) {
    if (near.includes(m)) return m;
  }
  return null;
}

/** Did the harness accept `marker` in the transcript text `appended` — as a
 *  prompt that started a turn, as input queued while the session was busy
 *  (`queue-operation` enqueue), or as input absorbed into the running turn
 *  (`queued_command` attachment)? Pure; whitespace-insensitive because the
 *  harness may rewrap text. Mirror of core's transcript_accepted_marker. */
export function transcriptAccepted(appended: string, marker: string): boolean {
  return transcriptAcceptance(appended, marker).accepted;
}

/** How the harness recorded an accepted prompt. `promptSource` is the
 *  `promptSource` of the user record that carries the marker ("typed" for
 *  typed input); "pasted" when that record has no such field and its text
 *  is wrapped in `<pasted_content`; null when the input was accepted as
 *  queued or absorbed input (those records carry no source) or not at all.
 *  Mirror of core's transcript_acceptance. Pure. */
export interface Acceptance {
  accepted: boolean;
  via: "prompt" | "queued" | "absorbed" | null;
  promptSource: string | null;
}

export function transcriptAcceptance(appended: string, marker: string): Acceptance {
  const none: Acceptance = { accepted: false, via: null, promptSource: null };
  const want = squashWs(marker);
  if (!want) return none;
  for (const raw of appended.split("\n")) {
    const line = raw.trim();
    if (!line) continue;
    let v: any;
    try {
      v = JSON.parse(line);
    } catch {
      continue;
    }
    let text: string | null = null;
    let via: Acceptance["via"] = null;
    if (v?.type === "user") {
      const c = v.message?.content;
      if (typeof c === "string") text = c;
      else if (Array.isArray(c)) {
        text = c
          .filter((b: any) => typeof b?.text === "string")
          .map((b: any) => b.text)
          .join("\n");
      }
      via = "prompt";
    } else if (v?.type === "queue-operation" && typeof v.content === "string") {
      text = v.content;
      via = "queued";
    } else if (v?.type === "attachment" && typeof v.attachment?.prompt === "string") {
      text = v.attachment.prompt;
      via = "absorbed";
    }
    if (text === null || !squashWs(text).includes(want)) continue;
    let promptSource: string | null = null;
    if (via === "prompt") {
      if (typeof v.promptSource === "string") promptSource = v.promptSource;
      else if (text.includes("<pasted_content")) promptSource = "pasted";
    }
    return { accepted: true, via, promptSource };
  }
  return none;
}

/** A prompt the harness recorded as something other than typed input. */
export function arrivedPasted(a: { promptSource: string | null }): boolean {
  return a.promptSource !== null && a.promptSource !== "typed";
}

async function fileSize(p: string): Promise<number> {
  try {
    return (await fs.stat(p)).size;
  } catch {
    return 0;
  }
}

async function readFrom(p: string, offset: number): Promise<string> {
  try {
    const fh = await fs.open(p, "r");
    try {
      const size = (await fh.stat()).size;
      if (size <= offset) return "";
      const buf = Buffer.alloc(size - offset);
      await fh.read(buf, 0, buf.length, offset);
      return buf.toString("utf8");
    } finally {
      await fh.close();
    }
  } catch {
    return "";
  }
}

/** How long to wait for proof that a submit landed. */
const SUBMIT_CONFIRM_MS = 6_000;
/** How long a pane showing a picker may hold up a submit before it fails. */
const CHOICE_WAIT_MS = 30_000;

/** Type `content` into the input box and submit it, verifying it landed.
 *
 *  Every message this process sends is typed in chunks, so it reaches the
 *  model as a typed prompt (ADR-033). A bracketed paste would reach it
 *  wrapped in `<pasted_content>`, which Claude Code treats as possibly not
 *  written by the user; attributed agent messages carry their own
 *  code-written envelope instead.
 *
 *  Verification: with a transcript, the submit counts as landed only when a
 *  record past the pre-submit size carries `marker` (default: the head of
 *  the content) as a prompt, a queued input or an absorbed input — so input
 *  typed while the session is busy counts once the harness queues it.
 *  Ladder: Enter; a bare second Enter; then, only while OUR draft is still
 *  visible, clear it and put it in again. Never Enter into a picker.
 *
 *  Throws WedgedInputError when every rung failed. */
export async function submitInput(
  target: string,
  raw: string,
  opts: { transcriptPath?: string; marker?: string } = {},
): Promise<SubmitResult> {
  const content = sanitizeForTyping(raw);
  // Every typed input is bounded, whichever path submits it (ask, the chat
  // engine's submit, a context message).
  checkInputSize(content);
  const { head, tail } = draftFragments(content);
  const marker = opts.marker ?? head;
  const lines = content.split("\n").length;

  // Never type into a picker: wait (bounded) for it to go away.
  const waitStart = Date.now();
  for (;;) {
    const { stdout } = await tmux(["capture-pane", "-t", target, "-p"]).catch(() => ({
      stdout: "",
      stderr: "",
    }));
    const choice = paneAwaitingChoice(stdout);
    if (!choice) break;
    if (Date.now() - waitStart > CHOICE_WAIT_MS) {
      throw new Error(`input blocked: the session is showing a prompt (${choice}) — not typing into it`);
    }
    await sleep(500);
  }

  let stalls = 0;
  const put = async () => {
    stalls += (await typeInto(target, content)).stalls;
    await waitForDraftVisible(target, head, tail, 30_000);
    await waitForInputSettled(target, 250, 10_000);
  };
  await put();

  for (let rung = 0; rung < 3; rung++) {
    if (rung === 2) {
      if (!(await draftPresent(target, head, tail))) throw new WedgedInputError(target, 2);
      await clearDraft(target, lines);
      await put();
    }
    const { stdout: pane } = await tmux(["capture-pane", "-t", target, "-p"]).catch(() => ({
      stdout: "",
      stderr: "",
    }));
    if (!draftStuck(pane, head, tail)) {
      const choice = paneAwaitingChoice(pane);
      if (choice) {
        throw new Error(`input blocked: a prompt appeared (${choice}) — refusing to press Enter into it`);
      }
    }
    const from = opts.transcriptPath ? await fileSize(opts.transcriptPath) : 0;
    await tmux(["send-keys", "-t", target, "Enter"]);
    let acceptance: Acceptance | null = null;
    if (opts.transcriptPath) {
      const start = Date.now();
      while (Date.now() - start < SUBMIT_CONFIRM_MS) {
        const a = transcriptAcceptance(await readFrom(opts.transcriptPath, from), marker);
        if (a.accepted) {
          acceptance = a;
          break;
        }
        await sleep(150);
      }
    } else if (await waitForDraftGone(target, head, tail, SUBMIT_CONFIRM_MS)) {
      acceptance = { accepted: true, via: null, promptSource: null };
    }
    if (acceptance) {
      const result: SubmitResult = { via: acceptance.via, promptSource: acceptance.promptSource, typingStalls: stalls };
      if (arrivedPasted(acceptance)) {
        console.error(
          `whatsapp: the prompt submitted to ${target} arrived as ${acceptance.promptSource} content, not typed input`,
        );
      }
      return result;
    }
  }
  throw new WedgedInputError(target, 3);
}

/** What a verified submit observed. */
export interface SubmitResult {
  /** How the harness accepted the input (null: no transcript to check). */
  via: Acceptance["via"];
  /** `promptSource` of the accepted prompt record; null when the input was
   *  queued or absorbed (the record of a queued input carries none). */
  promptSource: string | null;
  /** Typed chunks whose echo did not appear in time (typeWithFlowControl). */
  typingStalls: number;
}

/** Poll until OUR draft is visible in the live input region (the text
 *  arrived and Enter will mean something). Best-effort. */
async function waitForDraftVisible(
  target: string,
  head: string,
  tail: string,
  deadlineMs: number,
): Promise<void> {
  const start = Date.now();
  while (Date.now() - start < deadlineMs) {
    if (await draftPresent(target, head, tail)) return;
    await sleep(100);
  }
}

/** Short recognizable prefix of the draft's first line, used to tell "our
 *  text is still sitting in the input" apart from every other ❯-prefixed row
 *  the TUI can show (permission pickers, placeholders). Matching on OUR text
 *  matters: a naive "input row not empty → press Enter again" would auto-
 *  accept the default option of a permission dialog. */
export function draftFragment(content: string): string {
  return draftFragments(content).head;
}

/** Head and tail markers for the pasted content.
 *
 *  The input box is a few rows tall, so a long payload scrolls and only its
 *  TAIL stays on screen — the first line is never visible. Matching the head
 *  alone made the verifier read every tall paste as "submit landed", so a
 *  wedged session sat with the prompt unsent and `ask` waited out its full
 *  timeout with no signal (2026-08-28). Matching either end covers the short
 *  and the tall shape. Mirror of core's draft_fragments. */
/** Is OUR draft currently visible in the live input row? Mirror of core's
 *  draft_present; gates the destructive recovery rung. */
export async function draftPresent(
  target: string,
  head: string,
  tail: string,
): Promise<boolean> {
  const { stdout } = await tmux(["capture-pane", "-t", target, "-p"]).catch(() => ({
    stdout: "",
    stderr: "",
  }));
  return stdout ? draftStuck(stdout, head, tail) : false;
}

export function draftFragments(content: string): { head: string; tail: string } {
  const lines = content.split("\n").filter((l) => l.trim().length > 0);
  // Counted in code points (Array.from), like core's `chars()`: a UTF-16
  // slice can cut an emoji's surrogate pair in half, and a lone surrogate
  // never matches the captured pane.
  const head = lines.length ? Array.from(lines[0].trim()).slice(0, 24).join("") : "";
  // LAST 24 chars of the whole content, matching core's draft_fragments. The
  // first 24 chars of the last line is wrong: a long final line wraps and its
  // start scrolls out of the input box, which is the very bug this fixes.
  const chars = Array.from(content.trimEnd());
  const tail = chars.slice(Math.max(0, chars.length - 24)).join("");
  return { head, tail };
}

/** Text after the LAST ❯ glyph on screen (trimmed), or null when no ❯ row is
 *  visible. The LAST one is the live input row — submitted messages re-render
 *  in the scrollback with a ❯ prefix too, so anything above it is history;
 *  treating history as "the draft is still there" false-fails after every
 *  successful submit and would re-paste duplicates via the recovery ladder. */
export function lastPromptRow(pane: string): string | null {
  let row: string | null = null;
  for (const line of pane.split("\n")) {
    const t = line.trimStart();
    if (t.startsWith("❯")) row = t.slice(1).trim();
  }
  return row;
}

/** Pure predicate behind waitForDraftGone: does the pane's live input row
 *  still carry OUR draft? Multiline pastes can render as a
 *  "[Pasted text #N +K lines]" chip instead of the literal draft — we pasted
 *  into this input, so a lingering chip is equally "our draft unsent".
 *  Matching on our fragment (never mere non-emptiness) is what keeps the
 *  recovery ladder from pressing Enter into a permission picker. Mirror of
 *  core/src/claude_session.rs::draft_stuck; shared vectors in
 *  core/testdata/submit_verify_vectors.json. */
export function liveInputRegion(pane: string): string | null {
  const lines = pane.split("\n");
  let idx = -1;
  for (let i = 0; i < lines.length; i++) {
    if (lines[i].trimStart().startsWith("❯")) idx = i;
  }
  if (idx < 0) return null;
  const head = lines[idx].trimStart().slice(1).trim();
  return [head, ...lines.slice(idx + 1).map((l) => l.trim())].join("\n");
}

/** Drop every whitespace character. The TUI hard-wraps a long line across
 *  pane rows, so a literal substring of the payload does not survive
 *  capture-pane — the wrap inserts a newline and an indent in the middle of
 *  it. Comparing with whitespace removed makes the match immune to where the
 *  wrap lands. Mirror of core's squash_ws. */
export function squashWs(s: string): string {
  return s.replace(/\s+/g, "");
}

export function draftStuck(pane: string, head: string, tail: string): boolean {
  const region = liveInputRegion(pane);
  if (region === null) return false;
  if (region.includes("[Pasted text")) return true;
  const r = squashWs(region);
  const h = squashWs(head);
  const t = squashWs(tail);
  return (h.length > 0 && r.includes(h)) || (t.length > 0 && r.includes(t));
}

/** Poll until the LIVE INPUT ROW no longer carries the draft fragment —
 *  submit landed (or the TUI moved to turn view). False on deadline: the
 *  draft is still sitting unsent in the input. */
export async function waitForDraftGone(
  target: string,
  head: string,
  tail: string,
  deadlineMs: number,
): Promise<boolean> {
  const start = Date.now();
  while (Date.now() - start < deadlineMs) {
    const { stdout } = await tmux(["capture-pane", "-t", target, "-p"]).catch(() => ({
      stdout: "",
      stderr: "",
    }));
    if (stdout && !draftStuck(stdout, head, tail)) return true;
    await sleep(150);
  }
  return false;
}

/** Poll the pane until consecutive captures stay identical for `settleMs`,
 *  capped at `deadlineMs`. Best-effort — proceeds even on timeout. */
async function waitForInputSettled(
  target: string,
  settleMs: number,
  deadlineMs: number,
): Promise<void> {
  const start = Date.now();
  let last = "";
  let lastChange = Date.now();
  while (Date.now() - start < deadlineMs) {
    const { stdout } = await tmux(["capture-pane", "-t", target, "-p"]).catch(() => ({
      stdout: "",
      stderr: "",
    }));
    if (stdout !== last) {
      last = stdout;
      lastChange = Date.now();
    } else if (Date.now() - lastChange >= settleMs) {
      return;
    }
    await sleep(50);
  }
}

/** Refuse the folder trust screen if it shows (a bot session never confirms
 *  it). Resolves true when the screen
 *  showed a ready input prompt (the readiness wait is then not needed). */
async function dismissTrustPrompt(target: string, timeoutMs: number): Promise<boolean> {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    const { stdout } = await tmux(["capture-pane", "-t", target, "-p"]).catch(() => ({
      stdout: "",
      stderr: "",
    }));
    // A start screen that must fail ends the start at once, before any key
    // is sent; a ready input prompt ends the start-screen checks
    // (start_screens.ts).
    const assessed = assess(stdout);
    if (assessed.kind === "ready") return true;
    if (assessed.kind === "screen") {
      const failing = startErrorOf(assessed.screen);
      if (failing) throw failing;
    }
    // The bot's sessions run in the workspace root, never in a folder
    // Nucleus created for them, so Claude Code's folder trust screen is
    // never confirmed here: the start fails with its named reason and no key
    // is sent (core: runner::trust, first real run 2026-11-22).
    if (assessed.kind === "screen" && assessed.screen.action === "answer-trust") {
      throw new StartError("folder-trust-not-allowed");
    }
    if (stdout.includes("❯") && !stdout.includes("trust")) return false;
    await sleep(200);
  }
  return false;
}

// Some pre-input screens look "ready" in the naive sense (they have the
// ❯ glyph) but actually want a numbered-option keypress before yielding
// the real input prompt. The big one in the wild: long-lived chat
// sessions launch into a "Resume from summary?" picker on `--resume`,
// where ❯ sits next to option 1 but neither "auto mode" nor "Try " is
// on screen — so the naive readiness check times out, the pool
// respawns, and the next window hits the same picker. Detect the
// picker, auto-dismiss with option 1 (the default, "Resume from
// summary"), and let the next poll see the real input row.
export async function waitForTuiReady(target: string, timeoutMs: number): Promise<void> {
  const start = Date.now();
  let resumeDismissAttempts = 0;
  const MAX_RESUME_DISMISSALS = 2;
  let mcpKeys = 0;
  let lastPane = "";
  while (Date.now() - start < timeoutMs) {
    const { stdout } = await tmux(["capture-pane", "-t", target, "-p"]).catch(() => ({
      stdout: "",
      stderr: "",
    }));
    lastPane = stdout;
    // One decision per screen (start_screens.ts assess): a status line of a
    // failing screen below the input row (not logged in) throws at once; a
    // ready input prompt returns; a failing dialog (the login picker, a
    // directory confirmation without a rule) throws at once. The rules are
    // bound to where their screen appears, so a resumed conversation that
    // quotes their texts is not that screen.
    const assessed = assess(stdout);
    if (assessed.kind === "ready") return;
    if (assessed.kind === "screen") {
      const failing = startErrorOf(assessed.screen);
      if (failing) throw failing;
    }
    const action = assessed.kind === "screen" ? assessed.screen.action : undefined;
    // The folder trust screen is never confirmed for a bot session (see
    // dismissTrustPrompt).
    if (action === "answer-trust") {
      throw new StartError("folder-trust-not-allowed");
    }
    // "New MCP server found in this project": continue without it, never a
    // row that enables a server (start_screens.ts mcpScreenKey).
    if (action === "answer-mcp-continue-without") {
      const key = mcpKeys < MCP_SCREEN_KEYS ? mcpScreenKey(stdout) : null;
      if (key) {
        mcpKeys += 1;
        await tmux(["send-keys", "-t", target, key]).catch(() => {});
      }
      await sleep(300);
      continue;
    }
    if (action === "answer-resume-from-summary") {
      if (resumeDismissAttempts >= MAX_RESUME_DISMISSALS) {
        throw new StartError("resume-from-summary-stuck", String(MAX_RESUME_DISMISSALS));
      }
      resumeDismissAttempts += 1;
      await tmux(["send-keys", "-t", target, "1"]).catch(() => {});
      await tmux(["send-keys", "-t", target, "Enter"]).catch(() => {});
      await sleep(300);
      continue;
    }
    await sleep(200);
  }
  // The screen goes to the local log only (review R2): it can hold an
  // account, a URL with a credential or restored conversation text.
  console.error(`whatsapp: session start: no ready input prompt within ${timeoutMs} ms (not-ready); screen: ${screenForLog(lastPane)}`);
  throw new StartError("not-ready", String(Math.round(timeoutMs / 1000)));
}

/** Poll `path` until its size stops changing for `settleMs`, then return that
 *  size. Mirrors core's `wait_for_transcript_quiet`.
 *
 *  Why the cursor cannot be taken at spawn time: on `--resume`, Claude Code
 *  shows the "Resume from summary" picker and `waitForTuiReady` auto-answers
 *  it with option 1. Answering injects a `Continue from where you left off.`
 *  user turn and the model replies to THAT. Both land in the transcript after
 *  the spawn cursor, so `askOnce` returned the phantom reply as the answer to
 *  the operator's message. On 2026-09-01 an operator DM got back "No response
 *  requested."; the real answer was written 20s later and never delivered.
 */
async function waitForTranscriptQuiet(
  path: string,
  settleMs: number,
): Promise<number | null> {
  const MAX_WAIT_MS = 60_000;
  const start = Date.now();
  let lastSize: number;
  try {
    lastSize = (await fs.stat(path)).size;
  } catch {
    return null;
  }
  let lastChange = Date.now();
  for (;;) {
    let size: number;
    try {
      size = (await fs.stat(path)).size;
    } catch {
      return null;
    }
    if (size !== lastSize) {
      lastSize = size;
      lastChange = Date.now();
    } else if (Date.now() - lastChange >= settleMs) {
      return size;
    }
    if (Date.now() - start >= MAX_WAIT_MS) return lastSize;
    await sleep(100);
  }
}

async function waitForAssistant(
  transcriptPath: string,
  fromOffset: number,
  maxWaitMs: number,
  quiescentMs: number,
  awaitTurnComplete: boolean,
): Promise<string> {
  const start = Date.now();
  let lastChange = Date.now();
  let lastSize = fromOffset;
  let buffer = "";
  let haveAssistant = false;

  while (Date.now() - start < maxWaitMs) {
    let size: number;
    try {
      const stat = await fs.stat(transcriptPath);
      size = stat.size;
    } catch {
      await sleep(200);
      continue;
    }
    if (size > lastSize) {
      const fd = await fs.open(transcriptPath, "r");
      try {
        const buf = Buffer.alloc(size - lastSize);
        await fd.read(buf, 0, buf.length, lastSize);
        buffer += buf.toString("utf-8");
        lastSize = size;
        lastChange = Date.now();
      } finally {
        await fd.close();
      }
      if (!haveAssistant) {
        haveAssistant = buffer.split("\n").some(lineIsAssistant);
      }
    }
    if (awaitTurnComplete) {
      // Definitive end-of-turn: once the model has emitted an assistant
      // message with stop_reason "end_turn" past our offset, the reply is
      // complete — return immediately, no quiescence wait. Text from a
      // tool_use-terminated message is mid-turn narration and is ignored.
      const finalText = extractLastAssistantText(buffer, true);
      if (finalText) return finalText;
    } else if (haveAssistant && Date.now() - lastChange > quiescentMs) {
      const text = extractLastAssistantText(buffer);
      if (text) return text;
    }
    await sleep(200);
  }
  throw new Error(`timed out after ${maxWaitMs}ms waiting for assistant response`);
}

function lineIsAssistant(line: string): boolean {
  const t = line.trim();
  if (!t) return false;
  try {
    const ev = JSON.parse(t);
    return ev?.type === "assistant";
  } catch {
    return false;
  }
}

/** Last assistant message's concatenated text. When `requireEndTurn` is
 *  set, only assistant messages whose `stop_reason` is "end_turn" count —
 *  text emitted before a tool call (stop_reason "tool_use") is mid-turn
 *  narration, not the final reply, and is skipped. */
export function extractLastAssistantText(buffer: string, requireEndTurn = false): string | null {
  let last: string | null = null;
  for (const raw of buffer.split("\n")) {
    const line = raw.trim();
    if (!line) continue;
    let ev: any;
    try {
      ev = JSON.parse(line);
    } catch {
      continue;
    }
    if (ev?.type !== "assistant") continue;
    if (requireEndTurn && ev?.message?.stop_reason !== "end_turn") continue;
    const content = ev?.message?.content;
    if (!Array.isArray(content)) continue;
    let text = "";
    for (const block of content) {
      if (block?.type === "text" && typeof block.text === "string") {
        text += block.text;
      }
    }
    const trimmed = text.trim();
    if (trimmed) last = trimmed;
  }
  return last;
}

function shellQuote(s: string): string {
  // Single-quote escape: it's → 'it'\''s'
  return `'${s.replace(/'/g, "'\\''")}'`;
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

// ---- daily compaction helpers (TS mirror of nucleus_core::claude_session) ----

/** One pass of the daily compaction (ADR-025). Mirror of core's
 *  `CompactionStats`. */
export interface CompactionStats {
  considered: number;
  compacted: number;
  skipped: number;
  failed: number;
}

/** The slash command the daily compaction types into the session. */
export const COMPACT_COMMAND = "/compact";

/** A session with fewer turns since its last compaction is not compacted. */
export const COMPACT_MIN_TURNS = 10;

/** The turn the daily compaction asks for before `/compact` (ADR-025): two
 *  labeled sections. SUMMARY goes to the diary; DURABLE is the memory
 *  flush — observations worth keeping that never made it into the diary.
 *  Split by splitRotationReply; a reply that ignores the format becomes a
 *  summary only. Mirror of core/src/claude_session.rs::SUMMARY_PROMPT. */
export const SUMMARY_PROMPT =
  "This session is compacted now. Reply with exactly two sections and no other text:\n" +
  "SUMMARY:\n" +
  "5-10 bullets for the diary — ongoing tasks, decisions made, " +
  "key facts about the user, open threads.\n" +
  "DURABLE:\n" +
  "Bullets for observations worth keeping beyond today that are NOT yet " +
  "recorded anywhere: decisions, corrections, recurring user preferences, " +
  "unresolved threads. Write none if everything durable is already recorded.";

/** Split the summary reply into summary + durable. The DURABLE header is
 *  matched line-anchored (last occurrence wins); a missing header, empty
 *  body, or literal "none" yields durable: null. Mirror of
 *  core/src/claude_session.rs::split_rotation_reply; shared vectors in
 *  core/testdata/rotation_reply_vectors.json. */
export function splitRotationReply(reply: string): { summary: string; durable: string | null } {
  const headerRest = (line: string, name: string): string | null => {
    const t = line.trim();
    if (t.length < name.length + 1) return null;
    if (t.slice(0, name.length).toUpperCase() !== name) return null;
    return t[name.length] === ":" ? t.slice(name.length + 1) : null;
  };
  const lines = reply.split("\n");
  let durableIdx = -1;
  for (let i = lines.length - 1; i >= 0; i--) {
    if (headerRest(lines[i], "DURABLE") !== null) {
      durableIdx = i;
      break;
    }
  }
  if (durableIdx < 0) return { summary: reply.trim(), durable: null };

  const durableParts = [headerRest(lines[durableIdx], "DURABLE") ?? "", ...lines.slice(durableIdx + 1)];
  let durable: string | null = durableParts.join("\n").trim();
  if (durable.replace(/\.+$/, "").toLowerCase() === "none" || durable === "") durable = null;

  const head = lines.slice(0, durableIdx);
  const summaryIdx = head.findIndex((l) => headerRest(l, "SUMMARY") !== null);
  const summary =
    summaryIdx >= 0
      ? [headerRest(head[summaryIdx], "SUMMARY") ?? "", ...head.slice(summaryIdx + 1)].join("\n").trim()
      : head.join("\n").trim();
  return { summary, durable };
}

/** Milliseconds from `now` until the next daily compaction: the next 04:00
 *  in NUCLEUS_TZ (then TZ, then UTC). Mirror of core's
 *  `duration_until_next_compaction`.
 *
 *  Testing override: NUCLEUS_COMPACTION_TEST_DELAY_SECONDS=<n> (a positive
 *  integer) makes it n seconds, to run the compaction end to end without
 *  waiting for 04:00. Leave it unset in production. */
export function msUntilNextCompaction(now: Date = new Date()): number {
  const override = process.env.NUCLEUS_COMPACTION_TEST_DELAY_SECONDS;
  if (override) {
    const secs = Number.parseInt(override, 10);
    if (Number.isFinite(secs) && secs > 0) return secs * 1000;
  }
  return msUntilNext4am(now, resolveTz());
}

export function resolveTz(): string {
  const cands = [process.env.NUCLEUS_TZ, process.env.TZ];
  for (const c of cands) {
    if (!c) continue;
    // Validate by attempting a formatter — invalid IANA name throws.
    try {
      new Intl.DateTimeFormat("en-US", { timeZone: c });
      return c;
    } catch {
      // try next
    }
  }
  return "UTC";
}

/** Milliseconds from `now` until the next 04:00 local time in `tz`.
 *  Mirror of `duration_until_next_4am`. */
export function msUntilNext4am(now: Date, tz: string): number {
  // Build "now" expressed in tz as the components we'd see on a wall
  // clock there. Intl.DateTimeFormat gives us those parts; we then build
  // a Date that points at "today 04:00 in tz" by formatting backwards
  // (Date.UTC computed via a probe).
  const fmt = new Intl.DateTimeFormat("en-CA", {
    timeZone: tz,
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
  });
  const parts = Object.fromEntries(fmt.formatToParts(now).map((p) => [p.type, p.value]));
  const localYear = Number(parts.year);
  const localMonth = Number(parts.month);
  const localDay = Number(parts.day);
  const localHour = Number(parts.hour);
  const localMinute = Number(parts.minute);
  const localSecond = Number(parts.second);

  // What instant corresponds to (localYear-localMonth-localDay 04:00:00)
  // in `tz`? We compute the tz offset at "now", apply it to get a target
  // UTC instant, then refine once to handle the DST edge case where the
  // 04:00 boundary is on a different offset than `now`.
  const nowUtcMs = now.getTime();
  const nowAsLocalMs = Date.UTC(
    localYear,
    localMonth - 1,
    localDay,
    localHour,
    localMinute,
    localSecond,
  );
  const offsetMs = nowAsLocalMs - nowUtcMs;

  const target0400Ms =
    Date.UTC(localYear, localMonth - 1, localDay, 4, 0, 0) - offsetMs;

  let delta = target0400Ms - nowUtcMs;
  // If 04:00 today already passed (or is *now* — be strict about
  // "next"), advance one full day.
  if (delta <= 0) delta += 24 * 60 * 60 * 1000;
  return delta;
}
