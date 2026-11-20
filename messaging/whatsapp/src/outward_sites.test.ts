// Package S3's invariant in the WhatsApp bot (assumption A5): every place in
// the bot's code that opens a network connection, starts a program or sends
// is listed here with its class; a new one fails this test until it is
// listed with its gate or its reason. The Rust half is
// core/src/swarm/outward_sites.rs.
//
// Forms: fetch(, makeWASocket(, .sendMessage(, spawn(, spawnSync(,
// execFile(, execFileSync(, execSync(, promisify(exec), net.connect(,
// createConnection(, http(s).request(, http(s).get(, new WebSocket(, and
// tmux's "new-window" (a session's start).

import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";

type Class =
  | { gated: string[] } // texts that must be in the file: the permit and its limit
  | { reason: string }
  | { s9: string }
  | { local: string };

const FORMS = [
  "fetch(",
  "makeWASocket(",
  ".sendMessage(",
  "spawn(",
  "spawnSync(",
  "execFile(",
  "execFileSync(",
  "execSync(",
  "promisify(exec)",
  "net.connect(",
  "createConnection(",
  "http.request(",
  "https.request(",
  "http.get(",
  "https.get(",
  "new WebSocket(",
  '"new-window"',
];

const SCRIPT_GATE = { gated: ["await enterScriptGate("] };
const OWN_BINARY = { local: "this Nucleus binary as a subprocess; its own outward acts are gated at their own sites" };

const SITES: Record<string, { count: number; class: Class }> = {
  "chat_engine.ts|spawn(": { count: 2, class: { local: "Session.spawn: the session's start takes its permit in claude_session.ts launchWindow" } },
  "check.ts|makeWASocket(": { count: 1, class: SCRIPT_GATE },
  "checked_output.ts|execFile(": { count: 1, class: OWN_BINARY },
  'claude_session.ts|"new-window"': { count: 1, class: { gated: ["requirePermit(opts.workspaceRoot, SESSION_START_MAX_MS)", "permit.maxMs"] } },
  "claude_session.ts|promisify(exec)": { count: 1, class: { local: "tmux has-session/new-session on this machine" } },
  "claude_session.ts|spawn(": { count: 2, class: { local: "tmux on this machine; Session.spawn's window is gated in launchWindow" } },
  "claude_session.ts|spawnSync(": { count: 1, class: OWN_BINARY },
  "discord_alert.ts|fetch(": { count: 1, class: { gated: ["const permit = await gate(ALERT_MAX_MS)", "AbortSignal.timeout(permit.maxMs)"] } },
  "index.ts|.sendMessage(": { count: 1, class: { gated: ["gate: (maxMs, longKey) => swarmPermit("] } },
  "index.ts|makeWASocket(": { count: 1, class: { s9: "the bot's own WhatsApp connection (connecting, receiving)" } },
  "index.ts|spawn(": { count: 3, class: { local: "tmux kill-session, this Nucleus binary, the QR viewer on this machine" } },
  "instance.ts|spawnSync(": { count: 1, class: OWN_BINARY },
  "list-groups.ts|makeWASocket(": { count: 1, class: SCRIPT_GATE },
  "proc_tree.ts|execFileSync(": { count: 1, class: { local: "ps: reads this machine's process table" } },
  // S4: `nucleus swarm writes <db>` and `nucleus swarm mark` (the role
  // rule and the write mark of this machine).
  "restore_gate.ts|execFileSync(": { count: 2, class: OWN_BINARY },
  "sandbox.ts|execFileSync(": { count: 1, class: OWN_BINARY },
  "send.ts|.sendMessage(": { count: 1, class: SCRIPT_GATE },
  "send.ts|makeWASocket(": { count: 1, class: SCRIPT_GATE },
  "swarm_gate.ts|execFile(": { count: 1, class: { local: "`nucleus swarm clock`: this machine's clock" } },
  "transcribe.ts|promisify(exec)": { count: 1, class: { local: "local speech-to-text and audio conversion programs" } },
  "scripts/redact-signal-logs.mjs|spawnSync(": { count: 1, class: { local: "lsof: reads this machine's open files" } },
};

/** Texts that must be in a file: gated calls that are not found by a form. */
const GATED_CALLS: [string, string][] = [
  ["outbound_drain.ts", "const permit = await this.d.gate(timeoutMs, `wa-send-${r.id}`)"],
  ["outbound_drain.ts", "withTimeout(settled, permit.maxMs)"],
  ["claude_session.ts", "await requirePermit(this.spawnOpts?.workspaceRoot ?? this.workspaceRoot, 0);"],
];

const ROOT = path.resolve(import.meta.dirname, "..");

function scan(): Map<string, number> {
  const out = new Map<string, number>();
  const files: string[] = [];
  for (const f of fs.readdirSync(path.join(ROOT, "src"))) {
    if (f.endsWith(".ts") && !f.endsWith(".test.ts")) files.push(path.join("src", f));
  }
  for (const f of fs.readdirSync(path.join(ROOT, "scripts"))) {
    if (/\.(m?js|ts)$/.test(f)) files.push(path.join("scripts", f));
  }
  for (const rel of files) {
    const key = rel.startsWith("src/") ? rel.slice(4) : rel;
    for (const raw of fs.readFileSync(path.join(ROOT, rel), "utf8").split("\n")) {
      const l = raw.trim();
      if (l.startsWith("//") || l.startsWith("*") || l.startsWith("/*")) continue;
      for (const form of FORMS) {
        const esc = form.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
        const re = /^[A-Za-z]/.test(form) ? new RegExp(`(?<![\\w.])${esc}`, "g") : new RegExp(esc, "g");
        const n = (l.match(re) ?? []).length;
        if (n) out.set(`${key}|${form}`, (out.get(`${key}|${form}`) ?? 0) + n);
      }
    }
  }
  return out;
}

test("every outward site of the bot is listed with its gate or its reason", () => {
  const found = scan();
  const unlisted = [...found.keys()].filter((k) => !(k in SITES));
  assert.deepEqual(unlisted, [], "list each new site in outward_sites.test.ts with its gate or its reason");
  for (const [k, s] of Object.entries(SITES)) {
    assert.equal(found.get(k), s.count, `${k}: listed ${s.count}, found ${found.get(k)}`);
    const file = k.split("|")[0];
    const text = fs.readFileSync(path.join(ROOT, file.startsWith("scripts/") ? file : path.join("src", file)), "utf8");
    if ("gated" in s.class) for (const g of s.class.gated) assert.ok(text.includes(g), `${k}: expected ${JSON.stringify(g)}`);
    if ("reason" in s.class) assert.match(s.class.reason, /^\([a-d]\)/);
  }
  for (const [file, t] of GATED_CALLS) {
    assert.ok(fs.readFileSync(path.join(ROOT, "src", file), "utf8").includes(t), `${file}: ${t}`);
  }
});
