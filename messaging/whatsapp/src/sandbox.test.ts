import { test } from "node:test";
import assert from "node:assert/strict";
import { SANDBOX_OFF, sandboxEnabled, sandboxSettings, type SandboxDeps } from "./sandbox.js";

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

const ON = '{"sandbox":{"enabled":true,"filesystem":{"allowWrite":["/v"],"denyWrite":[]}}}';

test("the off settings match the Rust text", () => {
  // nucleus_core::sandbox::OFF_SETTINGS
  assert.equal(SANDBOX_OFF, '{"sandbox":{"enabled":false}}');
});

test("without the switch the sessions get the off settings and the binary is not run", () => {
  const calls: string[][] = [];
  for (const toml of [null, "", "[claude]\nbinary = \"claude\"\n", "[sandbox]\nenabled = false\n", "[sandbox]\nenabled = \"true\"\n"]) {
    assert.equal(sandboxSettings("/ws", "agentic", deps(toml, "/ws/target/release/nucleus", ON, calls)), SANDBOX_OFF);
  }
  assert.equal(calls.length, 0);
});

test("with the switch on the binary's settings are passed", () => {
  const calls: string[][] = [];
  const toml = "[sandbox] # ADR-041\nenabled = true # stage 2\n[sandbox.extra_write]\nagentic = [\"/srv/x\"]\n";
  assert.equal(sandboxEnabled("/ws", deps(toml, null, ON)), true);
  assert.equal(sandboxSettings("/ws", "agentic", deps(toml, "/bin/nucleus", ON + "\n", calls)), ON);
  assert.deepEqual(calls, [["/bin/nucleus", "sandbox", "settings", "--profile", "agentic", "--workspace", "/ws"]]);
});

test("with the switch on a failure refuses the spawn", () => {
  const toml = "[sandbox]\nenabled = true\n";
  assert.throws(() => sandboxSettings("/ws", "agentic", deps(toml, null, ON)), /not built/);
  assert.throws(() => sandboxSettings("/ws", "agentic", deps(toml, "/b", new Error("exit 1"))), /failed: exit 1/);
  assert.throws(() => sandboxSettings("/ws", "agentic", deps(toml, "/b", "not json")), /no JSON/);
  assert.throws(() => sandboxSettings("/ws", "agentic", deps(toml, "/b", SANDBOX_OFF)), /did not turn the sandbox on/);
});
