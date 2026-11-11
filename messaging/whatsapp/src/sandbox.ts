// The write sandbox of the WhatsApp sessions (ADR-041 layer 2).
//
// The Rust side owns the write lists (`nucleus_core::sandbox`); this file
// only decides what to pass as `--settings` when a session is spawned:
//
// - `[sandbox] enabled` is not true in nucleus.toml: `SANDBOX_OFF`, the
//   same text the Rust sessions get, so a sandbox the operator turns on in
//   his user settings for his interactive sessions does not reach the bots.
// - it is true: the output of `nucleus sandbox settings --profile <p>`. When
//   that fails (no built binary, an error, output that does not turn the
//   sandbox on) the spawn fails: a session never starts unsandboxed while
//   the switch is on.

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { findNucleusBin, parseToml } from "./config.js";

/** Identical to `nucleus_core::sandbox::OFF_SETTINGS`. */
export const SANDBOX_OFF = '{"sandbox":{"enabled":false}}';

/** The Nucleus write profiles a WhatsApp session can run with. Chat, brain
 *  dump and job sessions write where skill fires do: `agentic`. */
export type WriteProfile = "utility" | "agentic" | "code" | "no-bash";

export interface SandboxDeps {
  /** nucleus.toml's text, or null when the file does not exist. */
  readToml(workspaceRoot: string): string | null;
  findBin(workspaceRoot: string): string | null;
  /** Run the binary; its stdout. Throws on a non-zero exit. */
  run(bin: string, args: string[], cwd: string): string;
}

export const realSandboxDeps: SandboxDeps = {
  readToml(workspaceRoot) {
    const p = path.join(workspaceRoot, "nucleus.toml");
    return fs.existsSync(p) ? fs.readFileSync(p, "utf-8") : null;
  },
  findBin: findNucleusBin,
  run(bin, args, cwd) {
    return execFileSync(bin, args, { cwd, encoding: "utf-8", timeout: 15_000, stdio: ["ignore", "pipe", "pipe"] });
  },
};

/** True when nucleus.toml sets `[sandbox] enabled = true`. */
export function sandboxEnabled(workspaceRoot: string, deps: SandboxDeps = realSandboxDeps): boolean {
  const text = deps.readToml(workspaceRoot);
  if (text === null) return false;
  return parseToml(text).sandbox?.enabled === true;
}

/** The `--settings` value for a session of `profile`. Throws when the
 *  switch is on and the settings cannot be produced. */
export function sandboxSettings(
  workspaceRoot: string,
  profile: WriteProfile = "agentic",
  deps: SandboxDeps = realSandboxDeps,
): string {
  if (!sandboxEnabled(workspaceRoot, deps)) return SANDBOX_OFF;
  const bin = deps.findBin(workspaceRoot);
  if (!bin) {
    throw new Error("[sandbox] enabled is true, but the nucleus binary is not built; the session is not started without its sandbox");
  }
  let out: string;
  try {
    out = deps.run(bin, ["sandbox", "settings", "--profile", profile, "--workspace", workspaceRoot], workspaceRoot).trim();
  } catch (e) {
    throw new Error(`[sandbox] enabled is true, but \`nucleus sandbox settings\` failed: ${(e as Error).message}`);
  }
  let parsed: any;
  try {
    parsed = JSON.parse(out);
  } catch {
    throw new Error("[sandbox] enabled is true, but `nucleus sandbox settings` printed no JSON");
  }
  if (parsed?.sandbox?.enabled !== true) {
    throw new Error("[sandbox] enabled is true, but `nucleus sandbox settings` did not turn the sandbox on");
  }
  return out;
}
