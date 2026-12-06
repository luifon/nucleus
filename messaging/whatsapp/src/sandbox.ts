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
// - ADR-049 C4 (fix round): the binary is asked with `--session`, so its
//   answer is the whole `--settings` value: the sandbox plus, when the
//   session cannot write that binary (sandbox on, the binary out of every
//   writable folder), the status line and the skill-use hook that run that
//   binary, and the file-tool deny rules of its folder. The program is the
//   binary this file starts (the one `findNucleusBin` returns): the Rust
//   side names itself, nothing here builds a path. Without a binary there
//   are no such keys (no reading, no skill record from the bot's sessions).
// - No binary: the off settings only when nucleus.toml cannot name the
//   sandbox at all (no file, or no `sandbox` text and no `\u` escape that
//   could spell it); otherwise the spawn is refused, because the switch
//   cannot be read safely here.

import { workspaceChildEnv } from "./workspace_env.js";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { parse as parseToml } from "smol-toml";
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
    return execFileSync(bin, args, { cwd, env:workspaceChildEnv(cwd), encoding: "utf-8", timeout: 15_000, stdio: ["ignore", "pipe", "pipe"] });
  },
};

/** True when the text of nucleus.toml could set the sandbox: it names
 *  `sandbox` or `swarm` in any letter case, or holds a `\u` / `\U` escape (a quoted
 *  TOML key can spell `sandbox` with escapes). Used only without the binary. */
export function mayNameSandbox(toml: string): boolean {
  return /sandbox|swarm/i.test(toml) || /\\[uU]/.test(toml);
}

const BOT_KEYS = ["allowUnsandboxedCommands", "enabled", "failIfUnavailable", "filesystem"];

function isStringArray(v: unknown): v is string[] {
  return Array.isArray(v) && v.every((e) => typeof e === "string");
}

const C4_KEYS = ["hooks", "permissions", "statusLine"];

/** True when the ADR-049 C4 keys of a session value have the shape the
 *  Rust builder gives (`session_settings::build`): one status line command
 *  and one Skill hook command, both running a binary with `--workspace`,
 *  and file-tool deny rules only. */
export function isNucleusSessionKeys(v: any): boolean {
  const cmd = (c: unknown, sub: string) =>
    typeof c === "string" && c.startsWith("cd '") && c.includes(` ${sub} --workspace '`) && !c.includes("stamp-skill");
  if (!v.statusLine || v.statusLine.type !== "command" || !cmd(v.statusLine.command, "usage limit-reading")) return false;
  const extra = Object.keys(v.statusLine).filter((k) => !["type", "command", "padding", "refreshInterval"].includes(k));
  if (extra.length) return false;
  const post = v.hooks?.PostToolUse;
  const hookKeys = Object.keys(v.hooks ?? {}).sort().join(",");
  if (!["PostToolUse", "PostToolUse,PreToolUse", "PostToolUse,PreToolUse,SessionStart"].includes(hookKeys) || !Array.isArray(post) || post.length !== 1) return false;
  if (v.hooks.PreToolUse !== undefined) {
    const pre = v.hooks.PreToolUse;
    if (!Array.isArray(pre) || pre.length !== 1 || pre[0].matcher !== "*" || !Array.isArray(pre[0].hooks) || pre[0].hooks.length !== 1) return false;
    const gate = pre[0].hooks[0];
    if (gate.type !== "command" || typeof gate.command !== "string" || !gate.command.startsWith("cd '")
      || !gate.command.endsWith(" approvals connector-gate || exit 2") || gate.onFailure !== "block" || gate.timeout !== 30) return false;
  }
  if (v.hooks.SessionStart !== undefined) {
    const start = v.hooks.SessionStart;
    if (!Array.isArray(start) || start.length !== 1 || start[0].matcher !== "startup"
      || !Array.isArray(start[0].hooks) || start[0].hooks.length !== 1) return false;
    const hook = start[0].hooks[0];
    if (hook?.type !== "command" || typeof hook.command !== "string" || !hook.command.startsWith("cd '")
      || !hook.command.endsWith(" engineers context --hook")) return false;
  }
  if (post[0].matcher !== "Skill" || !Array.isArray(post[0].hooks) || post[0].hooks.length !== 1) return false;
  if (post[0].hooks[0].type !== "command" || !cmd(post[0].hooks[0].command, "skills record-use")) return false;
  const deny = v.permissions?.deny;
  if (Object.keys(v.permissions ?? {}).join(",") !== "deny" || !isStringArray(deny) || deny.length === 0) return false;
  return deny.every((r) => /^(Edit|Write|MultiEdit|NotebookEdit|Read)\(\/\/.+\/\*\*\)$/.test(r));
}

/** True when `v` is exactly a bot profile's sandbox object as
 *  `nucleus_core::sandbox::Sandbox::settings_value` renders it with the
 *  switch on: nothing that disables or widens the sandbox. */
export function isCompleteBotSandbox(v: any): boolean {
  if (!v || typeof v !== "object" || Array.isArray(v)) return false;
  if (Object.keys(v).join(",") !== "sandbox") return false;
  const sb = v.sandbox;
  if (!sb || typeof sb !== "object") return false;
  const keys = Object.keys(sb).filter((key) => key !== "network").sort();
  if (keys.join(",") !== BOT_KEYS.join(",")) return false;
  if (sb.enabled !== true || sb.failIfUnavailable !== true || sb.allowUnsandboxedCommands !== false) return false;
  if (sb.network !== undefined) {
    const network = sb.network;
    if (!network || Object.keys(network).sort().join(",") !== "allowedDomains,strictAllowlist"
      || network.strictAllowlist !== true || !isStringArray(network.allowedDomains)) return false;
  }
  const fs = sb.filesystem;
  if (!fs || typeof fs !== "object") return false;
  const keysFs = Object.keys(fs).sort().join(",");
  if (!["allowWrite,denyWrite", "allowWrite,denyRead,denyWrite"].includes(keysFs)
    || (fs.denyRead !== undefined && !isStringArray(fs.denyRead))) return false;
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
    out = deps.run(bin, ["sandbox", "settings", "--session", "--profile", profile, "--workspace", workspaceRoot], workspaceRoot).trim();
  } catch (e) {
    throw new Error(`\`nucleus sandbox settings\` failed; the session is not started: ${(e as Error).message}`);
  }
  let parsed: any;
  try {
    parsed = JSON.parse(out);
  } catch {
    throw new Error("`nucleus sandbox settings` printed no JSON; the session is not started");
  }
  const toml = deps.readToml(workspaceRoot);
  if (toml && /swarm|\\[uU]/i.test(toml)) {
    const config = parseToml(toml) as { swarm?: { enabled?: boolean }; sandbox?: { swarm_build_domains?: unknown } };
    if (config.swarm?.enabled === true) {
      const domains = config.sandbox?.swarm_build_domains ?? [];
      if (parsed?.sandbox?.network?.strictAllowlist !== true || !isStringArray(domains)
        || JSON.stringify(parsed.sandbox.network.allowedDomains) !== JSON.stringify(domains) || !parsed.hooks?.PreToolUse) {
        throw new Error("nucleus sandbox settings did not enforce the configured swarm network and connector gate");
      }
    }
  }
  if (JSON.stringify(parsed) === SANDBOX_OFF) return SANDBOX_OFF;
  // 2026-12-05: with the switch off the binary still prints the file-tool
  // deny rules of the secrets folders next to `{"enabled": false}`. That
  // answer was refused here, so no chat session could start with the
  // sandbox off. Accept exactly that shape: the off sandbox plus Read deny
  // rules, nothing else.
  if (parsed && typeof parsed === "object" && JSON.stringify(parsed.sandbox) === '{"enabled":false}') {
    const { sandbox: _off, permissions, ...rest } = parsed;
    const deny = permissions?.deny;
    if (Object.keys(rest).length === 0 && permissions && Object.keys(permissions).join(",") === "deny"
      && isStringArray(deny) && deny.every((r) => /^Read\(\/\/.+\/\*\*\)$/.test(r))) {
      return JSON.stringify(parsed);
    }
  }
  // ADR-049 C4: the keys come only with a complete sandbox, and only in the
  // shape the Rust builder gives.
  if (parsed && typeof parsed === "object" && C4_KEYS.some((k) => k in parsed)) {
    const { statusLine, hooks, permissions, env, ...rest } = parsed;
    if (rest.sandbox?.network !== undefined) {
      if (!env || Object.keys(env).join(",") !== "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS"
        || env.CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS !== "0") {
        throw new Error("nucleus sandbox settings did not disable independent agent team sessions");
      }
    } else if (env !== undefined) {
      throw new Error("nucleus sandbox settings printed an unexpected session environment");
    }
    if (!isNucleusSessionKeys({ statusLine, hooks, permissions }) || !isCompleteBotSandbox(rest)
      || (rest.sandbox.network !== undefined && !hooks.PreToolUse)) {
      throw new Error("`nucleus sandbox settings` printed settings that are neither off nor a complete sandbox with Nucleus's session keys; the session is not started");
    }
    return JSON.stringify(parsed);
  }
  if (!isCompleteBotSandbox(parsed) || parsed.sandbox.network !== undefined) {
    throw new Error("`nucleus sandbox settings` printed settings that are neither off nor a complete sandbox; the session is not started");
  }
  return JSON.stringify(parsed);
}
