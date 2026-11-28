// The send gate in the WhatsApp bot (ADR-049 package S3).
//
// The same rules as the Rust gate (`core/src/swarm/gate.rs`,
// `permit_with` / `permit_long_with`), on the same files: the stored answer
// `memory/swarm/answer.json` (its Ed25519 signature checked with
// `[swarm] decider_key` on every call), the promise `memory/swarm/promise.json`
// (read first: a running promise forbids every permit, assumption A7) and
// the outage path's state `memory/swarm/outage.json` (package S2b). Both
// gates decide every case of `core/fixtures/swarm-permit-cases.json`
// (`swarm_gate.test.ts`, `core/src/swarm/permit_cases.rs`).
//
// - Nothing is cached: every call reads the settings, the files and the
//   clock again.
// - A missing, unreadable or newer-format answer file refuses.
// - The clock is the machine's sleep-counting clock and boot identity, read
//   from `nucleus swarm clock` (Node.js has no clock that counts sleep on
//   macOS); a clock that cannot be read refuses.
// - With `[swarm] enabled = false` (or no nucleus.toml) the answer is "not
//   in a swarm: allowed", without a deadline, and nothing else is read.
//
// A permit is taken immediately before the act and covers its maximum: the
// caller runs the act with at most `permit.maxMs`. A long act (a maximum
// above `[swarm] act_max`) has a key; when the stored answer does not cover
// it, the gate writes a request in `memory/swarm/long-acts/` for the
// reporter and refuses with `long-answer-pending`; `permit.release()`
// removes the request when the act ends.

import { createPublicKey, verify as edVerify } from "node:crypto";
import { execFile } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { parse as parseToml } from "smol-toml";
import { workspaceChildEnv } from "./workspace_env.js";
import { tryDeviceGuard } from "./device_guard.js";

export const ANSWER_FILE = "memory/swarm/answer.json";
export const PROMISE_FILE = "memory/swarm/promise.json";
export const OUTAGE_FILE = "memory/swarm/outage.json";
export const LONG_ACTS_DIR = "memory/swarm/long-acts";
const ANSWER_FORMAT = 1;
const PROMISE_FORMAT = 1;
const LONG_FORMAT = 1;
/** swarm_proto::wire::MAX_VALIDITY_MS */
export const MAX_VALIDITY_MS = 300_000;
/** swarm_proto::wire::MAX_PROMISE_MS: an unusable promise record binds
 *  for this long (review S2b-03). */
export const MAX_PROMISE_MS = 300_000;
/** outage::OUTAGE_FORMAT */
const OUTAGE_FORMAT = 2;
/** swarm::long_act::REQUEST_LIFE */
const LONG_REQUEST_LIFE_MS = 120_000;

/** The sleep-counting clock and the boot identity (None when unreadable). */
export interface ClockReading {
  nowMs: number;
  bootId: string | null;
  /** L-1: the Rust loader's checks of the workspace's swarm settings
   *  (absent: not asked). */
  settingsOk?: boolean;
  bootstrapUntilMs?: number;
  /** Local, bounded diagnostic; never a decider response or secret value. */
  problem?: string;
}

export type ClockSource = () => Promise<ClockReading>;

function clockCause(text:string):string|null {
  if(text.includes("NUCLEUS_DECIDER_URL in the environment differs"))return "NUCLEUS_DECIDER_URL in the process environment differs from workspace .env";
  const lines=text.replace(/\x1b\[[0-9;]*m/g,"").split("\n").map(line=>line.trim());
  const settings=lines.find(line=>line.startsWith("Settings refused:"));
  if(settings)return settings.slice(0,500);
  const rows=lines.map(line=>line.match(/^(.+?)\s{2,}(ON|REFUSED)\s+(.+)$/)).filter(row=>row!==null);
  const refused=rows.find(row=>row[2]==="REFUSED")??rows.find(row=>row[2]==="ON");
  return refused?`${refused[1]}: ${refused[3]}`.slice(0,500):null;
}
async function clockSettingsProblem(nucleusBin:string,ws:string,text:string):Promise<string> {
  const known=clockCause(text);if(known)return known;
  return new Promise(resolve=>{
    execFile(nucleusBin,["instance","check"],{cwd:ws,env:workspaceChildEnv(ws),timeout:5_000,killSignal:"SIGKILL",encoding:"utf8"},(_err,out,err)=>{
      resolve(clockCause(`${out}\n${err}`)??"workspace settings validation failed; run nucleus instance check");
    });
  });
}
/** Read the local clock (5 s), with a bounded settings diagnosis (5 s)
 *  when the loader refuses. No decider or network call is made. */
export function binaryClock(nucleusBin: string, ws?: string): ClockSource {
  return () =>
    new Promise((resolve) => {
      const failed=(problem:string):ClockReading=>({nowMs:0,bootId:null,settingsOk:ws?false:undefined,problem});
      const args = ws ? ["swarm", "clock", "--workspace", ws] : ["swarm", "clock"];
      execFile(nucleusBin, args, { timeout: 5_000, killSignal: "SIGKILL", encoding: "utf8", env: ws ? workspaceChildEnv(ws) : process.env }, (err, stdout, stderr) => {
        if (err) {
          const cause=clockCause(`${stdout}\n${stderr}`);
          return resolve(failed(cause??(err.killed?"clock subprocess exceeded its 5 s timeout":`clock subprocess failed (${err.code??err.signal??"unknown status"})`)));
        }
        let v:{boot_id?:unknown;now_ms?:unknown;settings_ok?:unknown;bootstrap_until_ms?:unknown};
        try {v=JSON.parse(stdout);}catch{return resolve(failed("clock subprocess returned invalid JSON"));}
        if(typeof v?.now_ms!=="number"||!Number.isFinite(v.now_ms)||v.now_ms<0||typeof v.boot_id!=="string"||!v.boot_id) {
          return resolve(failed("clock subprocess returned no valid clock or boot identity"));
        }
        if(ws&&v.settings_ok!==true) {
          void clockSettingsProblem(nucleusBin,ws,stderr).then(problem=>resolve(failed(problem)),()=>resolve(failed("clock settings diagnosis failed; run nucleus instance check")));
          return;
        }
        resolve({nowMs:v.now_ms,bootId:v.boot_id,settingsOk:ws?true:undefined,bootstrapUntilMs:typeof v.bootstrap_until_ms==="number"?v.bootstrap_until_ms:undefined});
      });
    });
}

export interface SwarmSettings {
  enabled: boolean;
  deciderKey: string;
  node: string;
  test: boolean;
  sendMarginMs: number;
  actMaxMs: number;
  reportEveryMs: number;
  requestTimeoutMs: number;
  promiseForMs: number;
  promiseGraceMs: number;
  outagePath: boolean;
  roleWatchEveryMs: number;
  whatsappBacklogMaxAgeMs: number;
  whatsappKeepaliveEveryMs: number;
  whatsappKeepaliveForMs: number;
  whatsappConnectTimeoutMs: number;
  whatsappLinkTimeoutMs: number;
  whatsappStopTimeoutMs: number;
}

/** `<n>s`, `<n>m` or `<n>h`, n > 0 (swarm_proto::duration::parse). */
export function parseDuration(text: string): number | null {
  const m = /^\s*(\d+)([smh])\s*$/.exec(text);
  if (!m) return null;
  const n = Number(m[1]);
  if (!Number.isSafeInteger(n) || n <= 0) return null;
  return n * (m[2] === "s" ? 1_000 : m[2] === "m" ? 60_000 : 3_600_000);
}

/** `[swarm]`, `[nodes] name` and `[instance] test` of `<ws>/nucleus.toml`;
 *  a missing file is the defaults (off); an unreadable one is null. */
export function readSettings(ws: string): SwarmSettings | null {
  let parsed: Record<string, unknown> = {};
  const p = path.join(ws, "nucleus.toml");
  try {
    parsed = parseToml(fs.readFileSync(p, "utf8")) as Record<string, unknown>;
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code !== "ENOENT") return null;
  }
  const sw = (parsed.swarm ?? {}) as Record<string, unknown>;
  const nodes = (parsed.nodes ?? {}) as Record<string, unknown>;
  const inst = (parsed.instance ?? {}) as Record<string, unknown>;
  const dur = (k: string, d: string): number | null => parseDuration(typeof sw[k] === "string" ? (sw[k] as string) : d);
  const values = {
    sendMarginMs: dur("send_margin", "5s"),
    actMaxMs: dur("act_max", "40s"),
    reportEveryMs: dur("report_every", "5s"),
    requestTimeoutMs: dur("request_timeout", "3s"),
    promiseForMs: dur("promise_for", "60s"),
    promiseGraceMs: dur("promise_grace", "2s"),
    roleWatchEveryMs: dur("role_watch_every", "2s"),
    whatsappBacklogMaxAgeMs: dur("whatsapp_backlog_max_age", "24h"),
    whatsappKeepaliveEveryMs: dur("whatsapp_keepalive_every", "168h"),
    whatsappKeepaliveForMs: dur("whatsapp_keepalive_for", "10s"),
    whatsappConnectTimeoutMs: dur("whatsapp_connect_timeout", "30s"),
    whatsappLinkTimeoutMs: dur("whatsapp_link_timeout", "120s"),
    whatsappStopTimeoutMs: dur("whatsapp_stop_timeout", "5s"),
  };
  if (Object.values(values).some((v) => v === null)) return null;
  if (values.whatsappBacklogMaxAgeMs! > 86_400_000 || values.whatsappKeepaliveEveryMs! >= 30 * 86_400_000 || values.whatsappKeepaliveForMs! >= values.whatsappKeepaliveEveryMs!) return null;
  return {
    enabled: sw.enabled === true,
    deciderKey: typeof sw.decider_key === "string" ? sw.decider_key : "",
    node: typeof nodes.name === "string" ? nodes.name : "local",
    test: inst.test === true,
    outagePath: sw.outage_path !== false,
    ...(values as Record<keyof typeof values, number>),
  };
}

export type Refusal =
  | "settings"
  | "no-decider-key"
  | "no-answer"
  | "unreadable"
  | "bad-signature"
  | "other-node"
  | "boot-id-unknown"
  | "rebooted"
  | "clock-behind"
  | "lower-term"
  | "names-nobody"
  | "names-other"
  | "expired"
  | "too-short"
  | "promise-running"
  | "promise-other-boot"
  | "promise-unreadable"
  | "outage-off"
  | "not-on-outage-path"
  | "peers-have-not-promised"
  | "outage-ended"
  | "long-answer-pending"
  | "long-act-waits-for-decider"
  | "act-too-long";

export interface Permit {
  granted: true;
  /** The act's maximum: the caller's time limit. */
  maxMs: number;
  /** The sleep-counting clock's reading the act must end before (null only
   *  with `[swarm]` off). */
  deadlineMs: number | null;
  /** Authority left at the clock sample used to issue the permit. */
  authorityRemainingMs?: number;
  /** Remove a long act's request (call when the act ended). */
  release(): void;
}

export interface Refused {
  granted: false;
  refusal: Refusal;
  /** Code-owned words for logs (`waits (send gate): …`). */
  text: string;
}

export type Decision = Permit | Refused;

const refused = (refusal: Refusal): Refused => ({ granted: false, refusal, text: `waits (send gate): ${refusal}` });

const SPKI_ED25519 = Buffer.from("302a300506032b6570032100", "hex");

function validPublicKey(b64: string): boolean {
  try {
    return Buffer.from(b64.trim(), "base64").length === 32 && /^[A-Za-z0-9+/=\s]+$/.test(b64);
  } catch {
    return false;
  }
}

/** Verify `sig` (base64) of `<domain>\n<body>` with the base64 key. */
export function verifySigned(publicKeyB64: string, domain: string, body: string, sigB64: string): boolean {
  try {
    const raw = Buffer.from(publicKeyB64.trim(), "base64");
    if (raw.length !== 32) return false;
    const key = createPublicKey({ key: Buffer.concat([SPKI_ED25519, raw]), format: "der", type: "spki" });
    return edVerify(null, Buffer.from(`${domain}\n${body}`, "utf8"), key, Buffer.from(sigB64.trim(), "base64"));
  } catch {
    return false;
  }
}

interface StoredAnswer {
  format: number;
  answer: { body: string; sig: string };
  sent_at_boot_ms: number;
  boot_id: string;
  highest_term: number;
}

interface Answer {
  to: string;
  seq: number;
  instance_kind: string;
  primary: string | null;
  term: number;
  validity_ms: number;
}

const isNum = (v: unknown): v is number => typeof v === "number" && Number.isFinite(v) && v >= 0;
const isStr = (v: unknown): v is string => typeof v === "string";

function readJson(file: string): { missing: true } | { missing: false; value: unknown } | null {
  let text: string;
  try {
    text = fs.readFileSync(file, "utf8");
  } catch (e) {
    return (e as NodeJS.ErrnoException).code === "ENOENT" ? { missing: true } : null;
  }
  try {
    return { missing: false, value: JSON.parse(text) };
  } catch {
    return null;
  }
}

/** The stored answer: "none", "bad" (unreadable or another format), or it. */
function loadAnswer(ws: string): "none" | "bad" | StoredAnswer {
  const r = readJson(path.join(ws, ANSWER_FILE));
  if (r === null) return "bad";
  if (r.missing) return "none";
  const v = r.value as Record<string, unknown>;
  const a = v?.answer as Record<string, unknown> | undefined;
  const ok =
    v && isNum(v.format) && a && isStr(a.body) && isStr(a.sig) && isNum(v.sent_at_boot_ms) && isStr(v.boot_id) &&
    typeof v.sent_at_wall === "number" && typeof v.received_at_wall === "number" && isNum(v.highest_term);
  if (!ok || v.format !== ANSWER_FORMAT) return "bad";
  return v as unknown as StoredAnswer;
}

/** The answer and its `until`, or why it cannot be used (gate::evaluate). */
function evaluate(stored: StoredAnswer, s: SwarmSettings, clock: ClockReading): { answer: Answer; untilMs: number } | Refusal {
  if (!validPublicKey(s.deciderKey)) return "no-decider-key";
  const domain = s.test ? "nucleus-swarm-answer-test-v1" : "nucleus-swarm-answer-v1";
  if (!verifySigned(s.deciderKey, domain, stored.answer.body, stored.answer.sig)) return "bad-signature";
  let a: Answer;
  try {
    a = JSON.parse(stored.answer.body) as Answer;
  } catch {
    return "bad-signature";
  }
  if (
    !a || !isStr(a.to) || !isNum(a.seq) || !isNum(a.term) || !isNum(a.validity_ms) ||
    !(a.primary === null || isStr(a.primary)) || a.instance_kind !== (s.test ? "test" : "live") ||
    !isStr((a as unknown as Record<string, unknown>).list_version) || !Array.isArray((a as unknown as Record<string, unknown>).nodes) ||
    typeof (a as unknown as Record<string, unknown>).as_of_wall !== "number"
  ) {
    return "bad-signature";
  }
  if (a.to !== s.node) return "other-node";
  if (clock.bootId === null) return "boot-id-unknown";
  if (clock.bootId !== stored.boot_id) return "rebooted";
  if (a.term < stored.highest_term) return "lower-term";
  if (clock.nowMs < stored.sent_at_boot_ms) return "clock-behind";
  return { answer: a, untilMs: stored.sent_at_boot_ms + a.validity_ms };
}

type Role = { primary: true; term: number; remainingMs: number } | { primary: false; why: Refusal };

function role(ws: string, s: SwarmSettings, clock: ClockReading): Role {
  const stored = loadAnswer(ws);
  if (stored === "none") return { primary: false, why: "no-answer" };
  if (stored === "bad") return { primary: false, why: "unreadable" };
  const e = evaluate(stored, s, clock);
  if (typeof e === "string") return { primary: false, why: e };
  const p = e.answer.primary;
  if (p === s.node) {
    return clock.nowMs < e.untilMs ? { primary: true, term: e.answer.term, remainingMs: e.untilMs - clock.nowMs } : { primary: false, why: "expired" };
  }
  return { primary: false, why: p === null ? "names-nobody" : "names-other" };
}

/** S9's read-only view, from this module's one answer decoder. A weekly
 * connection requires a fresh verified answer naming somebody else (or
 * nobody); a refused send permit alone is not evidence of being a worker.
 * This read takes no permit and writes no promise/long-act record. */
export async function connectionRole(ws: string, clock: ClockSource): Promise<"off" | "named" | "worker" | "unknown"> {
  const settings = readSettings(ws);
  if (!settings) return "unknown";
  if (!settings.enabled) return "off";
  const now = await clock();
  if (now.settingsOk === false) return "unknown";
  if (now.bootstrapUntilMs !== undefined && now.nowMs < now.bootstrapUntilMs) return "named";
  const stored = loadAnswer(ws);
  if (stored === "none" || stored === "bad") return "unknown";
  const evaluated = evaluate(stored, settings, now);
  if (typeof evaluated === "string") return "unknown";
  if (evaluated.answer.primary === settings.node) return "named";
  return now.nowMs < evaluated.untilMs ? "worker" : "unknown";
}

/** Write `bytes` through a flushed temporary file and a rename (mode 0600). */
function writePrivate(file: string, text: string): void {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  const tmp = path.join(path.dirname(file), `.${path.basename(file)}.tmp`);
  const fd = fs.openSync(tmp, "w", 0o600);
  try {
    fs.writeSync(fd, text);
    fs.fsyncSync(fd);
  } finally {
    fs.closeSync(fd);
  }
  fs.renameSync(tmp, file);
}

/** promise::check: a record of this boot binds until its own end (its
 *  stored length); one of another boot, unreadable or of an unknown format
 *  is replaced by a promise of MAX_PROMISE_MS from now and refuses
 *  (review S2b-03, S2b-08). */
function checkPromise(ws: string, _s: SwarmSettings, clock: ClockReading): Refusal | null {
  const r = readJson(path.join(ws, PROMISE_FILE));
  if (r !== null && r.missing) return null;
  const v = r?.missing === false ? (r.value as Record<string, unknown>) : null;
  const readable = !!v && v.format === PROMISE_FORMAT && isStr(v.boot_id) && isNum(v.made_at_boot_ms) && isNum(v.length_ms);
  const usable = readable && clock.bootId !== null && v!.boot_id === clock.bootId;
  if (!usable) {
    if (clock.bootId === null) return "promise-other-boot";
    try {
      writePrivate(
        path.join(ws, PROMISE_FILE),
        JSON.stringify({ format: PROMISE_FORMAT, boot_id: clock.bootId, made_at_boot_ms: clock.nowMs, length_ms: MAX_PROMISE_MS, to: "", to_term: 0 }),
      );
    } catch {
      // The refusal stands either way.
    }
    return readable ? "promise-other-boot" : "promise-unreadable";
  }
  const end = (v.made_at_boot_ms as number) + (v.length_ms as number);
  return clock.nowMs < end ? "promise-running" : null;
}

/** outage::permit_end: the end E of the outage permit, or why none. */
function outageEnd(ws: string, s: SwarmSettings, clock: ClockReading): number | Refusal {
  if (!s.outagePath) return "outage-off";
  const r = readJson(path.join(ws, OUTAGE_FILE));
  const o = r?.missing === false ? (r.value as Record<string, unknown>) : null;
  if (!o || o.format !== OUTAGE_FORMAT || o.active !== true) return "not-on-outage-path";
  if (clock.bootId !== o.boot_id) return "rebooted";
  const stored = loadAnswer(ws);
  if (stored === "none" || stored === "bad") return "not-on-outage-path";
  const e = evaluate(stored, s, clock);
  if (typeof e === "string") return "not-on-outage-path";
  if (e.answer.primary !== s.node || e.answer.term !== o.term || e.answer.seq !== o.answer_seq || !isNum(o.entered_at_boot_ms) || o.entered_at_boot_ms >= e.untilMs) {
    return "not-on-outage-path";
  }
  // The committed end E (review S2b-02): set only when a complete set of
  // promises of a round arrived before the deadline.
  if (!isNum(o.end_ms)) return "peers-have-not-promised";
  return clock.nowMs >= o.end_ms ? "outage-ended" : o.end_ms;
}

/** long_act::path */
export function longActPath(ws: string, key: string): string {
  const name = [...key].map((c) => (/[A-Za-z0-9_-]/.test(c) ? c : "_")).slice(0, 120).join("");
  return path.join(ws, LONG_ACTS_DIR, `${name}.json`);
}

function requestLong(ws: string, key: string, wantMs: number, clock: ClockReading): void {
  if (clock.bootId === null) return;
  const want = Math.min(wantMs, MAX_VALIDITY_MS);
  writePrivate(
    longActPath(ws, key),
    JSON.stringify({ format: LONG_FORMAT, boot_id: clock.bootId, want_validity_ms: want, expires_at_boot_ms: clock.nowMs + want + LONG_REQUEST_LIFE_MS }),
  );
}

const noRelease = (): void => {};

/** The permit decision with given settings and clock (`[swarm]` on). */
export function decideWith(ws: string, s: SwarmSettings, clock: ClockReading, maxMs: number, longKey: string | null): Decision {
  const longOverhead = s.sendMarginMs + s.reportEveryMs + s.requestTimeoutMs;
  const longLimit = Math.max(0, MAX_VALIDITY_MS - longOverhead);
  const long = maxMs > s.actMaxMs;
  if (long && (longKey === null || maxMs > longLimit)) return refused("act-too-long");
  // A7: the promise first.
  const pr = checkPromise(ws, s, clock);
  if (pr) return refused(pr);
  const needed = maxMs + s.sendMarginMs;
  const grant = (authorityRemainingMs: number): Permit => {
    const file = long && longKey !== null ? longActPath(ws, longKey) : null;
    return {
      granted: true,
      maxMs,
      deadlineMs: clock.nowMs + maxMs,
      authorityRemainingMs: authorityRemainingMs - s.sendMarginMs,
      release: file ? () => fs.rmSync(file, { force: true }) : noRelease,
    };
  };
  const r = role(ws, s, clock);
  if (r.primary) {
    if (needed < r.remainingMs) return grant(r.remainingMs);
    if (long && longKey !== null) {
      try {
        requestLong(ws, longKey, maxMs + longOverhead, clock);
      } catch {
        return refused("settings");
      }
      return refused("long-answer-pending");
    }
    return refused("too-short");
  }
  const e = outageEnd(ws, s, clock);
  if (typeof e === "string") return refused(r.why);
  if (long) return refused("long-act-waits-for-decider");
  return needed < e - clock.nowMs ? grant(e - clock.nowMs) : refused("too-short");
}

/** The permit for an act of `maxMs` (a long act: with `longKey`). */
export async function permit(ws: string, clock: ClockSource, maxMs: number, longKey: string | null = null): Promise<Decision> {
  const s = readSettings(ws);
  if (s === null) return refused("settings");
  if (!s.enabled) return { granted: true, maxMs, deadlineMs: null, release: noRelease };
  const first = await clock();
  // L-1: settings the Rust loader refuses give no permit here either.
  if (first.settingsOk === false) return refused("settings");
  if (first.bootstrapUntilMs !== undefined && maxMs <= s.actMaxMs
      && first.nowMs + maxMs + s.sendMarginMs < first.bootstrapUntilMs) {
    const second = await clock();
    if (second.settingsOk !== false && second.bootId !== null && second.bootId === first.bootId
        && second.nowMs >= first.nowMs && second.bootstrapUntilMs !== undefined
        && second.nowMs + maxMs + s.sendMarginMs < second.bootstrapUntilMs) {
      return { granted: true, maxMs, deadlineMs: second.nowMs + maxMs, authorityRemainingMs: second.bootstrapUntilMs - second.nowMs - s.sendMarginMs, release: noRelease };
    }
    return refused("settings");
  }
  const d = decideWith(ws, s, first, maxMs, longKey);
  if (!d.granted) return d;
  // L-1: a second reading after the decision: the decision holds only if
  // the same boot is running and the act still fits at the later time
  // (the time the reading and the decision took is no longer uncovered).
  const second = await clock();
  if (second.bootId === null || second.bootId !== first.bootId || second.nowMs < first.nowMs) {
    d.release();
    return refused("boot-id-unknown");
  }
  const again = decideWith(ws, s, second, maxMs, longKey);
  if (!again.granted) {
    d.release();
    return again;
  }
  // `again` names the same long-act request as `d` (if any): not released.
  return d;
}

/** One device, one process. These private SQLite locks release on crash;
 * a stopped bot is immediately available, without a heartbeat-age guess. */
function scriptOwners(ws:string):{release():void}|{refused:string} {
  const bot=tryDeviceGuard(ws,"bot");
  if(!bot)return {refused:"the bot is running; stop it first (decision D-S9.3)"};
  const device=tryDeviceGuard(ws,"device");
  if(!device){bot.release();return {refused:"the device is already in use; stop its process first (decision D-S9.3)"};}
  return {release(){device.release();bot.release();}};
}
async function scriptPermit(ws:string,clock:ClockSource,maxMs?:number):Promise<{maxMs:number|null}|{refused:string}> {
  const settings=readSettings(ws);if(!settings)return {refused:"the [swarm] settings cannot be read"};
  if(!settings.enabled)return {maxMs:null};
  const decision=await permit(ws,clock,maxMs??settings.actMaxMs,"wa-diagnostic");
  if(!decision.granted)return {refused:decision.text};
  decision.release();return {maxMs:decision.maxMs};
}
/** Readable diagnostic preflight; enterScriptGate holds the same ownership
 * for the actual process, so the launch cannot race a bot start. */
export async function scriptGate(ws:string,clock:ClockSource,_wallNowMs=Date.now()):Promise<{maxMs:number|null}|{refused:string}> {
  const owners=scriptOwners(ws);if("refused" in owners)return owners;
  try{return await scriptPermit(ws,clock);}finally{owners.release();}
}
/** D-S9.3 applies even with swarm off: that instance is its own primary,
 * but a diagnostic still must not share the running bot's device. */
export async function enterScriptGate(name:string,ws:string,nucleusBin:string|null,maxMs?:number):Promise<void> {
  const owners=scriptOwners(ws);
  if("refused" in owners){console.error(`${name}: ${owners.refused}`);process.exit(4);}
  process.once("exit",()=>owners.release());
  const clock=binaryClock(nucleusBin??"nucleus",ws);
  const allowed=await scriptPermit(ws,clock,maxMs);
  if("refused" in allowed){console.error(`${name}: waits (send gate): ${allowed.refused}`);process.exit(4);}
  if(allowed.maxMs!==null) {
    setTimeout(()=>{console.error(`${name}: the connection permit ended`);process.exit(5);},allowed.maxMs).unref();
    const settings=readSettings(ws)!;
    const watch=setInterval(()=>{void permit(ws,clock,0).then(decision=>{if(!decision.granted)process.exit(5);decision.release();}).catch(()=>process.exit(5));},settings.roleWatchEveryMs/2);
    watch.unref();
  }
}

/** The clock of the workspace's own built `nucleus` (release, then debug;
 *  else `nucleus` on PATH). */
export function workspaceClock(ws: string): ClockSource {
  for (const p of ["target/release/nucleus", "target/debug/nucleus"]) {
    const full = path.join(ws, p);
    if (fs.existsSync(full)) return binaryClock(full, ws);
  }
  return binaryClock("nucleus", ws);
}

/** A refused permit as an error (the Rust `swarm::gate::Waits`): the act was
 *  not attempted; callers take none of their failure paths. */
export class SendGateWaits extends Error {
  constructor(public readonly refusal: Refusal) {
    super(`waits (send gate): ${refusal}`);
    this.name = "SendGateWaits";
  }
}

/** The permit for an act, or a SendGateWaits error. */
export async function requirePermit(ws: string, maxMs: number, clock: ClockSource = workspaceClock(ws), longKey: string | null = null): Promise<Permit> {
  const d = await permit(ws, clock, maxMs, longKey);
  if (!d.granted) throw new SendGateWaits(d.refusal);
  return d;
}

/** The longest a session's start may take on its permit (the window's
 *  creation; claude_session::SESSION_START_MAX). */
export const SESSION_START_MAX_MS = 10_000;
