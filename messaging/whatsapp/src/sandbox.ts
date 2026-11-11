// The write sandbox of the WhatsApp sessions (ADR-041 layer 2).
//
// The Rust side owns the decision and the write lists
// (`nucleus_core::sandbox`); this file only asks it and checks the answer:
//
// - The nucleus binary exists: `nucleus sandbox settings --profile <p>`
//   decides, with a conforming TOML parser, whether `[sandbox] enabled` is on
//   (every spelling: `[sandbox]`, `["sandbox"]`, `"enabled" = true`,
//   `sandbox.enabled = true`, an inline table). Its output must be exactly
//   the off settings or a complete bot sandbox object (enabled,
//   failIfUnavailable true, allowUnsandboxedCommands false, both lists);
//   anything else, or a failure, refuses the spawn.
// - No binary: the off settings only when nucleus.toml cannot name the
//   sandbox at all (no file, or no `sandbox` text and no `\u` escape that
//   could spell it); otherwise the spawn is refused, because the switch
//   cannot be read safely here.

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { findNucleusBin } from "./config.js";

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

/** True when the text of nucleus.toml could set the sandbox: it names
 *  `sandbox` in any letter case, or holds a `\u` / `\U` escape (a quoted
 *  TOML key can spell `sandbox` with escapes). Used only without the binary. */
export function mayNameSandbox(toml: string): boolean {
  return /sandbox/i.test(toml) || /\\[uU]/.test(toml);
}

const BOT_KEYS = ["allowUnsandboxedCommands", "enabled", "failIfUnavailable", "filesystem"];

function isStringArray(v: unknown): v is string[] {
  return Array.isArray(v) && v.every((e) => typeof e === "string");
}

/** True when `v` is exactly a bot profile's sandbox object as
 *  `nucleus_core::sandbox::Sandbox::settings_value` renders it with the
 *  switch on: nothing that disables or widens the sandbox. */
export function isCompleteBotSandbox(v: any): boolean {
  if (!v || typeof v !== "object" || Array.isArray(v)) return false;
  if (Object.keys(v).join(",") !== "sandbox") return false;
  const sb = v.sandbox;
  if (!sb || typeof sb !== "object" || Object.keys(sb).sort().join(",") !== BOT_KEYS.join(",")) return false;
  if (sb.enabled !== true || sb.failIfUnavailable !== true || sb.allowUnsandboxedCommands !== false) return false;
  const fs = sb.filesystem;
  if (!fs || typeof fs !== "object" || Object.keys(fs).sort().join(",") !== "allowWrite,denyWrite") return false;
  return isStringArray(fs.allowWrite) && isStringArray(fs.denyWrite) && fs.denyWrite.length > 0;
}

/** The `--settings` value for a session of `profile`. Throws when the
 *  decision cannot be made safely or the binary's answer is not exactly the
 *  off settings or a complete sandbox object. */
export function sandboxSettings(
  workspaceRoot: string,
  profile: WriteProfile = "agentic",
  deps: SandboxDeps = realSandboxDeps,
): string {
  const bin = deps.findBin(workspaceRoot);
  if (!bin) {
    const text = deps.readToml(workspaceRoot);
    if (text === null || !mayNameSandbox(text)) return SANDBOX_OFF;
    throw new Error(
      "nucleus.toml may configure [sandbox], but the nucleus binary is not built; the session is not started without its sandbox decision",
    );
  }
  let out: string;
  try {
    out = deps.run(bin, ["sandbox", "settings", "--profile", profile, "--workspace", workspaceRoot], workspaceRoot).trim();
  } catch (e) {
    throw new Error(`\`nucleus sandbox settings\` failed; the session is not started: ${(e as Error).message}`);
  }
  let parsed: any;
  try {
    parsed = JSON.parse(out);
  } catch {
    throw new Error("`nucleus sandbox settings` printed no JSON; the session is not started");
  }
  if (JSON.stringify(parsed) === SANDBOX_OFF) return SANDBOX_OFF;
  if (!isCompleteBotSandbox(parsed)) {
    throw new Error("`nucleus sandbox settings` printed settings that are neither off nor a complete sandbox; the session is not started");
  }
  return JSON.stringify(parsed);
}
