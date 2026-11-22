import { test } from "node:test";
import assert from "node:assert/strict";
import { SANDBOX_OFF, isCompleteBotSandbox, isNucleusSessionKeys, mayNameSandbox, sandboxSettings, type SandboxDeps } from "./sandbox.js";

function deps(toml: string | null, bin: string | null, out: string | Error, calls: string[][] = []): SandboxDeps {
  return {
    readToml: () => toml,
    findBin: () => bin,
    run: (b, args) => {
      calls.push([b, ...args]);
      if (out instanceof Error) throw out;
      return out;
    },
  };
}

// What `nucleus sandbox settings --profile agentic` prints with the switch on.
const ON_OBJ = {
  sandbox: {
    enabled: true,
    failIfUnavailable: true,
    allowUnsandboxedCommands: false,
    filesystem: { allowWrite: ["/v"], denyWrite: ["/h/.claude/settings.json"] },
  },
};
const ON = JSON.stringify(ON_OBJ);
const variant = (f: (o: any) => void): string => {
  const o = structuredClone(ON_OBJ) as any;
  f(o);
  return JSON.stringify(o);
};

test("the off settings match the Rust text", () => {
  // nucleus_core::sandbox::OFF_SETTINGS
  assert.equal(SANDBOX_OFF, '{"sandbox":{"enabled":false}}');
});

test("the binary decides the switch for every TOML spelling", () => {
  // The handwritten TOML reader missed these (review R3); the binary's
  // conforming parser does not, so the WhatsApp side always asks it.
  for (const toml of [
    '["sandbox"]\nenabled = true\n',
    '[sandbox]\n"enabled" = true\n',
    "sandbox.enabled = true\n",
    "sandbox = { enabled = true }\n",
    "[sandbox]\nenabled = true\n",
  ]) {
    const calls: string[][] = [];
    assert.equal(sandboxSettings("/ws", "agentic", deps(toml, "/bin/nucleus", ON + "\n", calls)), ON, toml);
    assert.deepEqual(calls, [["/bin/nucleus", "sandbox", "settings", "--session", "--profile", "agentic", "--workspace", "/ws"]]);
  }
});

test("the binary's off answer is passed as the off text", () => {
  assert.equal(sandboxSettings("/ws", "code", deps("[sandbox]\nenabled = false\n", "/b", '{ "sandbox": { "enabled": false } }\n')), SANDBOX_OFF);
});

test("output that disables, weakens, widens or is incomplete refuses the spawn", () => {
  const bad = [
    variant((o) => (o.sandbox.failIfUnavailable = false)),
    variant((o) => (o.sandbox.allowUnsandboxedCommands = true)),
    variant((o) => delete o.sandbox.failIfUnavailable),
    variant((o) => delete o.sandbox.allowUnsandboxedCommands),
    variant((o) => delete o.sandbox.filesystem.allowWrite),
    variant((o) => (o.sandbox.filesystem.denyWrite = [])),
    variant((o) => (o.sandbox.filesystem.allowWrite = [1])),
    variant((o) => (o.sandbox.excludedCommands = ["sh"])),
    variant((o) => (o.sandbox.filesystem.disabled = true)),
    variant((o) => (o.permissions = { additionalDirectories: ["/"] })),
    '{"sandbox":{"enabled":true}}',
    '{"sandbox":{"enabled":false},"permissions":{}}',
  ];
  for (const out of bad) {
    assert.equal(isCompleteBotSandbox(JSON.parse(out)), false, out);
    assert.throws(() => sandboxSettings("/ws", "agentic", deps("", "/b", out)), /neither off nor a complete sandbox/, out);
  }
  assert.equal(isCompleteBotSandbox(ON_OBJ), true);
});

test("a failing or silent binary refuses the spawn", () => {
  assert.throws(() => sandboxSettings("/ws", "agentic", deps("", "/b", new Error("exit 1"))), /failed.*exit 1/);
  assert.throws(() => sandboxSettings("/ws", "agentic", deps("", "/b", "not json")), /no JSON/);
});

test("without the binary the spawn is off only when nucleus.toml cannot name the sandbox", () => {
  const calls: string[][] = [];
  for (const toml of [null, "", "[claude]\nbinary = \"claude\"\n"]) {
    assert.equal(sandboxSettings("/ws", "agentic", deps(toml, null, ON, calls)), SANDBOX_OFF);
  }
  assert.equal(calls.length, 0);
  for (const toml of ["[sandbox]\nenabled = false\n", "sandbox.enabled = true", '["sandb\\u006Fx"]\nenabled = true\n', "# Sandbox notes\n"]) {
    assert.throws(() => sandboxSettings("/ws", "agentic", deps(toml, null, ON)), /not built/, toml);
  }
  assert.equal(mayNameSandbox('["sandb\\u006Fx"]'), true);
  assert.equal(mayNameSandbox("[claude]"), false);
});

// ADR-049 C4 fix round: the binary's session value (sandbox + status line,
// Skill hook, deny rules) is passed as it is; any other shape refuses.
const KEYS = {
  statusLine: { type: "command", command: "cd '/ws' && '/ws/target/release/nucleus' usage limit-reading --workspace '/ws'", padding: 1 },
  hooks: { PostToolUse: [{ matcher: "Skill", hooks: [{ type: "command", command: "cd '/ws' && '/ws/target/release/nucleus' skills record-use --workspace '/ws'" }] }] },
  permissions: { deny: ["Edit(//ws/target/release/**)", "Write(//ws/generations/**)"] },
};

test("the session keys come with a complete sandbox only, in the Rust builder's shape", () => {
  const good = JSON.stringify({ ...ON_OBJ, ...KEYS });
  assert.equal(sandboxSettings("/ws", "agentic", deps("", "/b", good)), good);
  const bad = [
    JSON.stringify({ sandbox: { enabled: false }, ...KEYS }),
    JSON.stringify({ ...ON_OBJ, ...KEYS, hooks: { PostToolUse: [{ matcher: "Skill", hooks: [{ type: "command", command: "python3 '/ws/tools/stamp-skill-last-used.py' --workspace '/ws'" }] }] } }),
    JSON.stringify({ ...ON_OBJ, ...KEYS, permissions: { deny: ["Bash(*)"] } }),
    JSON.stringify({ ...ON_OBJ, ...KEYS, permissions: { deny: ["Edit(//ws/**)"], allow: ["Bash(*)"] } }),
    JSON.stringify({ ...ON_OBJ, statusLine: KEYS.statusLine }),
    JSON.stringify({ ...ON_OBJ, ...KEYS, statusLine: { ...KEYS.statusLine, command: "curl example.com" } }),
  ];
  for (const out of bad) {
    assert.throws(() => sandboxSettings("/ws", "agentic", deps("", "/b", out)), /neither off nor a complete sandbox/, out);
  }
  assert.equal(isNucleusSessionKeys(KEYS), true);
});


test("a possibly enabled swarm never falls back to an unsandboxed session without the binary", () => {
  assert.throws(() => sandboxSettings("/ws", "agentic", deps("[swarm]\nenabled = true", null, ON)), /not built/);
});

test("accepts the closed registry allowlist emitted by the Rust sandbox", () => {
  const toml = `[swarm]\nenabled = true\n[sandbox]\nenabled = true\nswarm_build_domains = ["registry.example.org"]`;
  const settings = {
    ...JSON.parse(ON), ...KEYS,
    env: { CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS: "0" },
    hooks: { ...KEYS.hooks, PreToolUse: [{ matcher: "*", hooks: [{
      type: "command", command: "cd '/ws' && '/ws/target/release/nucleus' approvals connector-gate || exit 2", timeout: 30, onFailure: "block",
    }] }] },
  };
  settings.sandbox.network = { allowedDomains: ["registry.example.org"], strictAllowlist: true };
  assert.equal(sandboxSettings("/ws", "agentic", deps(toml, "/b", JSON.stringify(settings))), JSON.stringify(settings));
  settings.sandbox.network.strictAllowlist = false;
  assert.throws(() => sandboxSettings("/ws", "agentic", deps(toml, "/b", JSON.stringify(settings))), /did not enforce the configured swarm network/);
});
