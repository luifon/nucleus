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
import ts from "typescript";

type Class =
  | { gated: string[] } // texts that must be in the file: the permit and its limit
  | { reason: string }
  | { receiveOnly: string[] }
  | { local: string };

const FORMS = [
  "fetch(",
  "makeWASocket(",
  "makeSocket(",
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
  // S3 fix round, S3-08: the other child-process forms.
  "exec(",
  "fork(",
];

const OWN_BINARY = { local: "this Nucleus binary as a subprocess; its own outward acts are gated at their own sites" };

const SITES: Record<string, { count: number; class: Class }> = {
  "wa_socket.ts|makeWASocket(": {count:1,class:{gated:['await gate(maxMs,"wa-connect")','grant.deadlineMs','setTimeout(']}},
  "wa_socket.ts|makeSocket(": {count:1,class:{receiveOnly:['await connectionRole(ws,clock)!=="worker"','silenceReceiveOnly(sock)','whatsappKeepaliveForMs','keys:{get:state.keys.get,set:async()=>{}}']}},
  "chat_engine.ts|spawn(": { count: 2, class: { local: "Session.spawn: the session's start takes its permit in claude_session.ts launchWindow" } },
  "checked_output.ts|execFile(": { count: 1, class: OWN_BINARY },
  'claude_session.ts|"new-window"': { count: 1, class: { gated: ["requirePermit(opts.workspaceRoot, SESSION_START_MAX_MS)", "permit.maxMs"] } },
  "claude_session.ts|promisify(exec)": { count: 1, class: { local: "tmux has-session/new-session on this machine" } },
  "claude_session.ts|spawn(": { count: 2, class: { local: "tmux on this machine; Session.spawn's window is gated in launchWindow" } },
  "claude_session.ts|spawnSync(": { count: 2, class: { local: "the Nucleus binary and the local Claude Code version check" } },
  "discord_alert.ts|fetch(": { count: 1, class: { gated: ["const permit = await gate(ALERT_MAX_MS)", "AbortSignal.timeout(permit.maxMs)"] } },
  "index.ts|.sendMessage(": { count: 1, class: { gated: ["gate: (maxMs, longKey) => swarmPermit("] } },
  "index.ts|spawn(": { count: 3, class: { local: "tmux kill-session, this Nucleus binary, the QR viewer on this machine" } },
  "instance.ts|spawnSync(": { count: 1, class: OWN_BINARY },
  "proc_tree.ts|execFileSync(": { count: 1, class: { local: "ps: reads this machine's process table" } },
  // S4: `nucleus swarm writes <db>` and `nucleus swarm mark` (the role
  // rule and the write mark of this machine).
  "restore_gate.ts|execFileSync(": { count: 2, class: OWN_BINARY },
  "sandbox.ts|execFileSync(": { count: 1, class: OWN_BINARY },
  "restore_gate.ts|exec(": { count: 1, class: { local: "a SQLite statement of the guarded database (not a program)" } },
  "claude_session.ts|promisified exec call": { count: 2, class: { local: "tmux has-session/new-session on this machine" } },
  "transcribe.ts|promisified exec call": { count: 2, class: { local: "local speech-to-text and audio conversion programs" } },
  "wa_socket.ts|.sendMessage(": { count: 1, class: { local: "the one socket call of a message; its callers hold the permit (index.ts drain, send.ts)" } },
  "send.ts|.sendMessage(": { count: 1, class: { gated: ["await enterScriptGate(", "await requirePermit(workspaceRoot, 20_000)", "permit.maxMs"] } },
  "swarm_gate.ts|execFile(": { count: 2, class: { local: "bounded `nucleus swarm clock` and read-only `nucleus instance check` on this machine" } },
  "transcribe.ts|promisify(exec)": { count: 1, class: { local: "local speech-to-text and audio conversion programs" } },
  "scripts/redact-signal-logs.mjs|spawnSync(": { count: 1, class: { local: "lsof: reads this machine's open files" } },
};

/** Every call of a promisified `exec` binding (`const x = promisify(exec)`)
 *  counts as a site of its own (S3-08). */
function promisifiedExecCalls(text: string): number {
  const names = [...text.matchAll(/const\s+(\w+)\s*=\s*promisify\(exec\)/g)].map((m) => m[1]);
  return names.reduce((n, name) => n + (text.match(new RegExp(`(?<![\\w.])${name}\\(`, "g")) ?? []).length, 0);
}

/** The file's text without comments (a gate named in a comment does not
 *  count, S3-08). */
function code(text: string): string {
  return text.replace(/\/\*[\s\S]*?\*\//g, "").replace(/(^|[^:"'`])\/\/.*$/gm, "$1");
}

/** Texts that must be in a file: gated calls that are not found by a form. */
const GATED_CALLS: [string, string][] = [
  ["index.ts", "await wa.openSocket("],
  ["send.ts", "await wa.openScriptSocket("],
  ["check.ts", "await wa.openScriptSocket("],
  ["list-groups.ts", "await wa.openScriptSocket("],
  ["link_device.ts", "await enterScriptGate("],
  ["link_device.ts", "await wa.openSocket("],
  ["outbound_drain.ts", "const permit = await this.d.gate(timeoutMs, `wa-send-${r.id}`)"],
  ["outbound_drain.ts", "withTimeout(settled, permit.maxMs)"],
  ["claude_session.ts", "await requirePermit(this.spawnOpts?.workspaceRoot ?? this.workspaceRoot, 0);"],
];

const ROOT = path.resolve(import.meta.dirname, "..");

/** S3 fix round, S3-08: every source file of the package (all folders but
 *  node_modules and build output), tests excluded. */
function sourceFiles(): string[] {
  const out: string[] = [];
  const walk = (rel: string) => {
    for (const e of fs.readdirSync(path.join(ROOT, rel), { withFileTypes: true })) {
      const r = rel ? path.join(rel, e.name) : e.name;
      if (e.isDirectory()) {
        if (!["node_modules", "dist", ".git"].includes(e.name)) walk(r);
      } else if (/\.(m?[jt]s)$/.test(e.name) && !/\.test\.[jt]s$/.test(e.name) && !e.name.endsWith(".d.ts")) {
        out.push(r);
      }
    }
  };
  walk("");
  return out.sort();
}

/** The code of a file by its parsed structure: the TypeScript compiler
 *  prints it without comments (a form named in a comment does not count). */
function structural(text: string, rel: string): string {
  const sf = ts.createSourceFile(rel, text, ts.ScriptTarget.Latest, true, rel.endsWith(".ts") ? ts.ScriptKind.TS : ts.ScriptKind.JS);
  return ts.createPrinter({ removeComments: true }).printFile(sf);
}

const SCANNED: string[] = [];

function scan(): Map<string, number> {
  const out = new Map<string, number>();
  const files = sourceFiles();
  for (const rel of files) {
    SCANNED.push(rel);
    const key = rel.startsWith("src/") ? rel.slice(4) : rel;
    const calls = promisifiedExecCalls(fs.readFileSync(path.join(ROOT, rel), "utf8"));
    if (calls) out.set(`${key}|promisified exec call`, calls);
    for (const raw of structural(fs.readFileSync(path.join(ROOT, rel), "utf8"), rel).split("\n")) {
      const l = raw.trim();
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
  // S3-08: no source file is left out (the list prints with --test-reporter=spec).
  assert.deepEqual(SCANNED, sourceFiles());
  for (const must of ["src/index.ts", "src/wa_socket.ts", "scripts/redact-signal-logs.mjs"]) assert.ok(SCANNED.includes(must), must);
  const unlisted = [...found.keys()].filter((k) => !(k in SITES));
  assert.deepEqual(unlisted, [], "list each new site in outward_sites.test.ts with its gate or its reason");
  for (const [k, s] of Object.entries(SITES)) {
    assert.equal(found.get(k), s.count, `${k}: listed ${s.count}, found ${found.get(k)}`);
    const file = k.split("|")[0];
    const text = code(fs.readFileSync(path.join(ROOT, file.startsWith("scripts/") ? file : path.join("src", file)), "utf8"));
    if ("gated" in s.class) for (const g of s.class.gated) assert.ok(text.includes(g), `${k}: expected ${JSON.stringify(g)}`);
    if ("reason" in s.class) assert.match(s.class.reason, /^\([a-d]\)/);
    if("receiveOnly" in s.class){
      for(const guard of s.class.receiveOnly)assert.ok(text.includes(guard),`${k}: ${guard}`);
      const body=text.slice(text.indexOf("export async function receiveOnlyDevice"));
      assert.doesNotMatch(body,/\bpermit\(|sendMessage\(|sendPresence|saveCreds|markRead/);
    }
  }
  for (const [file, t] of GATED_CALLS) {
    assert.ok(code(fs.readFileSync(path.join(ROOT, "src", file), "utf8")).includes(t), `${file}: ${t}`);
  }
});

type SocketCall = { root: string; name: string };

function baileysSocketDeclaration(decl: ts.Declaration | undefined): boolean {
  return !!decl && /@whiskeysockets[\\/]baileys[\\/]lib[\\/]Socket[\\/]/.test(decl.getSourceFile().fileName);
}

function socketCalls(source: ts.SourceFile, checker: ts.TypeChecker): SocketCall[] {
  const result: SocketCall[] = [];
  const socket = (node: ts.Expression) => {
    const type = checker.getNonNullableType(checker.getTypeAtLocation(node));
    return checker.getPropertyOfType(type, "sendMessage")?.declarations?.some(baileysSocketDeclaration)
      || checker.getPropertyOfType(type, "groupLeave")?.declarations?.some(baileysSocketDeclaration);
  };
  const access = (node: ts.Expression): node is ts.PropertyAccessExpression | ts.ElementAccessExpression =>
    ts.isPropertyAccessExpression(node) || ts.isElementAccessExpression(node);

  function visit(node: ts.Node): void {
    if (ts.isCallExpression(node)) {
      const expression = node.expression;
      let receiver = expression;
      while (access(receiver)) receiver = receiver.expression;
      const signature = checker.getResolvedSignature(node)?.declaration;
      const isSocketMethod = access(expression) && (
        socket(receiver) || socket(expression.expression) || baileysSocketDeclaration(signature)
      );
      const name = ts.isPropertyAccessExpression(expression) ? expression.name.text
        : ts.isElementAccessExpression(expression) && ts.isStringLiteralLike(expression.argumentExpression)
          ? expression.argumentExpression.text : "<dynamic>";
      if (isSocketMethod) result.push({ root: receiver.getText(source), name });
    }
    ts.forEachChild(node, visit);
  }
  visit(source);
  return result;
}

function socketProgram(files: string[], fixture?: { file: string; text: string }): ts.Program {
  const config = ts.readConfigFile(path.join(ROOT, "tsconfig.json"), ts.sys.readFile);
  const options = ts.parseJsonConfigFileContent(config.config, ts.sys, ROOT).options;
  const host = ts.createCompilerHost(options);
  if (fixture) {
    const original = host.getSourceFile.bind(host);
    host.getSourceFile = (name, version, onError, create) => name === fixture.file
      ? ts.createSourceFile(name, fixture.text, version, true)
      : original(name, version, onError, create);
  }
  return ts.createProgram(files, options, host);
}

test("an aliased socket in a nested source file is found by the inventory", () => {
  const file = path.join(ROOT, "src/fixtures/nested.ts");
  const text = "import type { WASocket } from '@whiskeysockets/baileys'; function fixture(connection: WASocket) { return connection.groupLeave('fixture'); }";
  const program = socketProgram([file], { file, text });
  assert.deepEqual(socketCalls(program.getSourceFile(file)!, program.getTypeChecker()),
    [{ root: "connection", name: "groupLeave" }]);
});

/** S3-04: a method of the WhatsApp socket object is called only in
 *  wa_socket.ts, and every method called there is listed with its class. */
test("every socket method call is in wa_socket.ts and listed there", async () => {
  const { SOCKET_METHODS } = await import("./wa_socket.js");
  const outside: string[] = [];
  const wrapper = "src/wa_socket.ts";
  const files = sourceFiles();
  const program = socketProgram(files.map((file) => path.join(ROOT, file)));
  const checker = program.getTypeChecker();
  const scanned = (relative: string) => {
    const source = program.getSourceFile(path.join(ROOT, relative));
    return source ? socketCalls(source, checker) : [];
  };
  for (const relative of files) {
    if (relative === wrapper) continue;
    for (const call of scanned(relative)) outside.push(`${relative}: ${call.root}.${call.name}`);
  }
  assert.deepEqual(outside, [], "call socket methods through wa_socket.ts");
  const inside = code(fs.readFileSync(path.join(ROOT, wrapper), "utf8"));
  const called = new Set(scanned(wrapper).map((call) => call.name));
  for (const name of called) assert.ok(name in SOCKET_METHODS, `wa_socket.ts calls ${name}, which is not listed`);
  for (const [name, m] of Object.entries(SOCKET_METHODS)) {
    if (m.class === "gated" && name !== "sendMessage") assert.match(inside, new RegExp(`gated\\(sock, gate, \\w+_MAX_MS, "wa-[a-z]+", \\(\\) => sock\\.${name}\\(`), `${name} takes a permit`);
  }
});
