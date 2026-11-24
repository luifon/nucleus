// The test instance (ADR-049 §6 step 2), as the WhatsApp package sees it.
//
// `[instance] test = true` in `nucleus.toml` marks a test instance: a
// complete Nucleus instance on another machine with a copy of the live
// databases, which default to acting on nothing real. Mirror of
// `nucleus_core::instance` (core/src/instance.rs). In a test instance:
//
// - every script resolves its workspace root through `enterInstance`: the
//   root it will use (NUCLEUS_WORKSPACE_ROOT, else the checkout) must be of
//   the same kind as the roots it was started in (the nearest nucleus.toml
//   folder at or above the working folder, and the checkout); a test
//   instance must have its own prefix and moves the process to its own tmux
//   server (TMUX_TMPDIR), as the Rust gate does (core/src/instance.rs);
// - every session this package starts gets the deny rule CONNECTOR_DENY
//   (`sessionDenyRules`, used by `launchWindow` in claude_session.ts, the one
//   place that builds a session's arguments);
// - the bot runs `nucleus instance check` at start and exits when it fails
//   (`requireInstanceCheck`);
// - by default the bot opens no WhatsApp connection: outbound is written to a
//   file (file_transport.ts `botTransport`), and the start-up step that
//   leaves old groups never runs; S14 permits one explicitly confirmed group
//   with its own device credentials and visibly prefixed output;
// - scripts that open their own connection (send, list-groups, check)
//   refuse to run (`exitIfTestInstance`), except send in confirmed group mode.

import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { workspaceChildEnv } from "./workspace_env.js";
import { spawnSync } from "node:child_process";
import { parse as parseTomlStrict } from "smol-toml";

/** The deny rule for the Claude login's connector tools. Claude Code names
 *  the tools of the connectors it fetches itself
 *  `mcp__claude_ai_<server>__<tool>`, and a deny rule may hold a glob in the
 *  tool-name position that must match the whole tool name (Claude Code
 *  documentation, "Configure permissions": "Tool name wildcards", "MCP"). */
export const CONNECTOR_DENY = "mcp__claude_ai_*";

/** The nearest folder at or above `dir` that holds a `nucleus.toml`. */
export function nearestRoot(dir: string): string | null {
  let d = path.resolve(dir);
  for (;;) {
    try {
      fs.lstatSync(path.join(d, "nucleus.toml"));
      return d;
    } catch {
      /* not here */
    }
    const up = path.dirname(d);
    if (up === d) return null;
    d = up;
  }
}

/** Where a script stands: the root it uses and the roots it started in. */
export interface Roots {
  resolved: string;
  starts: string[];
}

/** The script's roots: it uses NUCLEUS_WORKSPACE_ROOT, else its checkout;
 *  it was started in the nearest nucleus.toml folder at or above the
 *  working folder and in its checkout (when that has a nucleus.toml). */
export function rootsFor(checkout: string, cwd: string, envRoot: string | undefined): Roots {
  const resolved = envRoot && envRoot.trim() ? envRoot.trim() : checkout;
  const starts: string[] = [];
  const near = nearestRoot(cwd);
  if (near) starts.push(near);
  if (nearestRoot(checkout) === path.resolve(checkout)) starts.push(path.resolve(checkout));
  return { resolved, starts };
}

/** A start root of the other kind than the resolved root, as a refusal. */
export function kindConflict(roots: Roots): string | null {
  const test = markedTest(roots.resolved);
  const kind = (t: boolean) => (t ? "a test instance" : "not a test instance");
  const bad = roots.starts.find((s) => markedTest(s) !== test);
  if (bad === undefined) return null;
  return `the process was started in ${bad} (${kind(!test)}) but uses the workspace root ${roots.resolved} (${kind(test)}); a process never mixes a test instance and a live one`;
}

/** The live instance's prefix (NUCLEUS_LAUNCHD_PREFIX unset). */
export const DEFAULT_PREFIX = "dev.nucleus";

function envFileValue(file: string, key: string): string | null {
  let text: string;
  try {
    text = fs.readFileSync(file, "utf8");
  } catch {
    return null;
  }
  let out: string | null = null;
  for (const line of text.split("\n")) {
    const t = line.trim();
    if (!t || t.startsWith("#")) continue;
    const eq = t.indexOf("=");
    if (eq < 0 || t.slice(0, eq).trim().replace(/^export\s+/, "") !== key) continue;
    let v = t.slice(eq + 1).trim();
    if (v.length >= 2 && ((v[0] === '"' && v.endsWith('"')) || (v[0] === "'" && v.endsWith("'")))) v = v.slice(1, -1);
    out = v.trim() || null;
  }
  return out;
}

/** NUCLEUS_LAUNCHD_PREFIX, the one prefix of an instance's machine-wide
 *  names: from the environment, else from `<root>/.env`. */
export function instancePrefix(root: string, env: NodeJS.ProcessEnv = process.env): string | null {
  const v = env.NUCLEUS_LAUNCHD_PREFIX?.trim();
  return v ? v : envFileValue(path.join(root, ".env"), "NUCLEUS_LAUNCHD_PREFIX");
}

/** Why `prefix` cannot be a test instance's prefix (mirror of Rust's
 *  `prefix_problem`), or null. */
export function prefixProblem(prefix: string | null): string | null {
  if (!prefix) return "NUCLEUS_LAUNCHD_PREFIX is not set; a test instance needs its own prefix for machine-wide names";
  if (prefix.startsWith(DEFAULT_PREFIX) || prefix.startsWith("nucleus")) {
    return `NUCLEUS_LAUNCHD_PREFIX = ${prefix} starts like the live instance's names; a test instance needs its own prefix`;
  }
  if (!/^[A-Za-z0-9][A-Za-z0-9.-]*$/.test(prefix)) return `NUCLEUS_LAUNCHD_PREFIX = ${prefix}: use letters, digits, . and - only`;
  return null;
}

/** Explicit real-service exception for takeover acceptance. The target is
 *  read only from this instance's .env, never another process's settings. */
export const TEST_GROUP_ENV = "NUCLEUS_TEST_WHATSAPP_GROUP_JID";
export type InstanceWhatsApp =
  | { mode: "file" | "whatsapp"; group: null; confirmed: false; instanceName: null }
  | { mode: "group"; group: string; confirmed: true; instanceName: string };

export function validTestGroupJid(jid: string): boolean {
  return jid.length <= 100 && /^[0-9]+(?:-[0-9]+)?@g\.us$/.test(jid);
}

/** Same cases as core/fixtures/instance-whatsapp-cases.json and Rust. */
export function instanceWhatsApp(
  test: boolean, mode: unknown, confirmed: unknown, group: string | null, prefix: string | null,
): InstanceWhatsApp {
  group = group?.trim() || null;
  if (!test) {
    if (mode !== undefined || confirmed !== undefined || group !== null) {
      throw new Error("test WhatsApp group settings are refused in a live instance");
    }
    return { mode: "whatsapp", group: null, confirmed: false, instanceName: null };
  }
  if (confirmed !== undefined && typeof confirmed !== "boolean") throw new Error("allow_real_whatsapp_to_test_group must be a boolean");
  if (mode === undefined || mode === "file") {
    if (confirmed === true || group !== null) throw new Error("test group settings require whatsapp_transport = group and explicit confirmation");
    return { mode: "file", group: null, confirmed: false, instanceName: null };
  }
  if (mode !== "group" || confirmed !== true || group === null || !validTestGroupJid(group)) {
    throw new Error("group transport requires a group JID in this instance's .env and allow_real_whatsapp_to_test_group = true");
  }
  const why = prefixProblem(prefix);
  if (why) throw new Error(why);
  return { mode: "group", group, confirmed: true, instanceName: prefix! };
}

/** Strict TOML for the new switches, while preserving the existing marker's
 *  fail-closed handling of malformed files that name none of these switches. */
export function readInstanceWhatsApp(root: string, env: NodeJS.ProcessEnv = process.env): InstanceWhatsApp {
  const group = envFileValue(path.join(root, ".env"), TEST_GROUP_ENV);
  let doc: Record<string, any> = {};
  try {
    doc = parseTomlStrict(fs.readFileSync(path.join(root, "nucleus.toml"), "utf8")) as Record<string, any>;
  } catch (e) {
    let text = "";
    try { text = fs.readFileSync(path.join(root, "nucleus.toml"), "utf8"); } catch { /* marker handles it */ }
    if (group || /whatsapp_transport|allow_real_whatsapp_to_test_group/.test(text)) throw e;
  }
  return instanceWhatsApp(markedTest(root), doc.instance?.whatsapp_transport,
    doc.instance?.allow_real_whatsapp_to_test_group, group, instancePrefix(root, env));
}

/** A separate auth folder prevents a copied live auth tree being reused.
 *  Refuse links before making a directory, including a linked private parent. */
export function whatsappAuthDir(root: string, mode: InstanceWhatsApp): string {
  if (mode.mode !== "group") return path.join(root, "messaging/whatsapp/auth");
  const canonical = fs.realpathSync(root);
  let current = canonical;
  for (const name of [".nucleus", "whatsapp-group-auth"]) {
    current = path.join(current, name);
    try { fs.mkdirSync(current, { mode: 0o700 }); }
    catch (e) { if ((e as NodeJS.ErrnoException).code !== "EEXIST") throw e; }
    const st = fs.lstatSync(current);
    if (!st.isDirectory() || st.isSymbolicLink() || st.uid !== process.getuid?.()) {
      throw new Error("the test group's auth path must be an owned directory inside this instance");
    }
  }
  if ((fs.statSync(current).mode & 0o077) !== 0) throw new Error("the test group's auth folder must have mode 0700");
  for (const name of fs.readdirSync(current)) {
    const st = fs.lstatSync(path.join(current, name));
    if (!st.isFile() || st.isSymbolicLink() || st.uid !== process.getuid?.() || st.nlink !== 1) {
      throw new Error("the test group's auth files must be owned regular files with no links");
    }
  }
  return current;
}

/** The folder of a test instance's own tmux server (TMUX_TMPDIR). */
export function tmuxTmpdir(prefix: string): string {
  return path.join("/tmp", `${prefix}.tmux`);
}

/** The instance a script runs as. */
export interface Instance {
  root: string;
  test: boolean;
  prefix: string | null;
}

/** Resolve the script's instance, or the reason it may not run. In a test
 *  instance, `env` gets TMUX_TMPDIR (the folder created, mode 0700, refused
 *  when another user owns it) and loses TMUX, so every tmux command of this
 *  process and its children reaches only the instance's own server. */
export function resolveInstance(
  checkout: string,
  cwd: string,
  env: NodeJS.ProcessEnv,
): { ok: true; instance: Instance } | { ok: false; reason: string } {
  const roots = rootsFor(checkout, cwd, env.NUCLEUS_WORKSPACE_ROOT);
  const conflict = kindConflict(roots);
  if (conflict) return { ok: false, reason: conflict };
  const test = markedTest(roots.resolved);
  const prefix = instancePrefix(roots.resolved, env);
  try { readInstanceWhatsApp(roots.resolved, env); }
  catch (e) { return { ok: false, reason: (e as Error).message }; }
  if (test) {
    const why = prefixProblem(prefix);
    if (why) return { ok: false, reason: why };
    const dir = tmuxTmpdir(prefix!);
    try {
      fs.mkdirSync(dir, { mode: 0o700 });
    } catch (e) {
      if ((e as NodeJS.ErrnoException).code !== "EEXIST") return { ok: false, reason: `cannot create ${dir}: ${(e as Error).message}` };
    }
    const st = fs.lstatSync(dir);
    if (!st.isDirectory() || st.uid !== process.getuid?.() || (st.mode & 0o077) !== 0) {
      return { ok: false, reason: `${dir} must be a folder of this user with mode 0700` };
    }
    env.TMUX_TMPDIR = dir;
    delete env.TMUX;
  }
  return { ok: true, instance: { root: roots.resolved, test, prefix } };
}

/** `resolveInstance` for this process; exits (78) when it may not run.
 *  `checkout` is the repository the script belongs to. */
export function enterInstance(script: string, checkout: string): Instance {
  const r = resolveInstance(checkout, process.cwd(), process.env);
  if (r.ok) return r.instance;
  process.stderr.write(`whatsapp ${script}: refused: ${r.reason}\n`);
  process.exit(REFUSED_IN_TEST);
}

/** Exit status of a script refused in a test instance (EX_CONFIG). */
export const REFUSED_IN_TEST = 78;

/** True unless the text of a `nucleus.toml` is clean TOML whose `instance.test`
 *  is false or absent. Malformed TOML, an `instance` that is not a table and
 *  a `test` that is not a boolean count as a test instance. Parsed with a
 *  TOML 1.0 parser (smol-toml), as Rust's `toml` crate does; the cases both
 *  languages must agree on are in core/fixtures/instance-marker-cases.json. */
export function markedTestText(text: string): boolean {
  let doc: Record<string, unknown>;
  try {
    doc = parseTomlStrict(text) as Record<string, unknown>;
  } catch {
    return true;
  }
  const inst = doc.instance;
  if (inst === undefined) return false;
  if (typeof inst !== "object" || inst === null || Array.isArray(inst) || inst instanceof Date) return true;
  const t = (inst as Record<string, unknown>).test;
  if (t === undefined) return false;
  return t !== false;
}

/** True when `<root>/nucleus.toml` marks a test instance, or exists and
 *  cannot be read. A missing file is false. */
export function markedTest(root: string): boolean {
  let text: string;
  try {
    text = fs.readFileSync(path.join(root, "nucleus.toml"), "utf8");
  } catch (e) {
    return (e as NodeJS.ErrnoException).code !== "ENOENT";
  }
  return markedTestText(text);
}

/** The deny rules a session starts with: `configured`, plus CONNECTOR_DENY
 *  when `test` is true and the list does not hold it. Pure. */
export function withConnectorDeny(configured: readonly string[], test: boolean): string[] {
  const out = [...configured];
  if (test) {
    for (const rule of [CONNECTOR_DENY, MCP_DENY]) if (!out.includes(rule)) out.push(rule);
  }
  return out;
}

/** Every MCP tool of every server (ADR-049 package 2, change 4; mirror of
 *  Rust's MCP_DENY): a test instance's sessions use no MCP server, also not
 *  a project's .mcp.json servers. Deny rules are evaluated before allow
 *  rules. */
export const MCP_DENY = "mcp__*";

/** A session's allow list: in a test instance without any `mcp__` entry. */
export function sessionAllowedTools(configured: readonly string[] | undefined, test: boolean): string[] {
  const list = [...(configured ?? [])];
  return test ? list.filter((r) => !r.startsWith("mcp__")) : list;
}

/** The test instance a session belongs to: the first marked folder among
 *  its working folder, NUCLEUS_WORKSPACE_ROOT and the current folder; null
 *  for a live instance. */
export function sessionTestRoot(workspaceRoot: string): string | null {
  const roots = [workspaceRoot, process.env.NUCLEUS_WORKSPACE_ROOT, process.cwd()].filter(
    (r): r is string => typeof r === "string" && r.length > 0,
  );
  return roots.find(markedTest) ?? null;
}

/** The folder name of a test instance's Claude Code configuration (mirror
 *  of Rust's CLAUDE_CONFIG_DIR_NAME). */
export const CLAUDE_CONFIG_DIR_NAME = "claude-config";

/** CLAUDE_CONFIG_DIR for a session: `<test root>/claude-config` in a test
 *  instance, null in a live one (Claude Code's default ~/.claude). */
export function claudeConfigDir(workspaceRoot: string): string | null {
  const root = sessionTestRoot(workspaceRoot);
  return root === null ? null : path.join(root, CLAUDE_CONFIG_DIR_NAME);
}

/** The Claude Code configuration folder of the sessions of `workspaceRoot`:
 *  `claudeConfigDir`, else ~/.claude. */
export function claudeHome(workspaceRoot: string): string {
  return claudeConfigDir(workspaceRoot) ?? path.join(os.homedir(), ".claude");
}

/** The deny rules for a session whose working folder is `workspaceRoot`: a
 *  test instance is that folder, NUCLEUS_WORKSPACE_ROOT or the current
 *  folder when any of them is marked. */
export function sessionDenyRules(configured: readonly string[] | undefined, workspaceRoot: string): string[] {
  return withConnectorDeny(configured ?? [], sessionTestRoot(workspaceRoot) !== null);
}

/** Run `nucleus instance check` in the workspace root. ok is false when the
 *  binary is missing or the check fails. */
export function runInstanceCheck(nucleusBin: string | null, workspaceRoot: string): { ok: boolean; output: string } {
  if (!nucleusBin) {
    return { ok: false, output: "the nucleus binary is not built (target/release/nucleus); the check cannot run" };
  }
  const r = spawnSync(nucleusBin, ["instance", "check"], { cwd: workspaceRoot, env:workspaceChildEnv(workspaceRoot), encoding: "utf8", timeout: 60_000 });
  const output = `${r.stdout ?? ""}${r.stderr ?? ""}${r.error ? `\n${r.error.message}` : ""}`;
  return { ok: r.status === 0 && !r.error, output };
}

/** In a test instance, exit unless `nucleus instance check` passes. */
export function requireInstanceCheck(test: boolean, nucleusBin: string | null, workspaceRoot: string): void {
  if (!test) return;
  const r = runInstanceCheck(nucleusBin, workspaceRoot);
  if (r.ok) return;
  process.stderr.write(`whatsapp: this test instance may not start:\n${r.output}\n`);
  process.exit(REFUSED_IN_TEST);
}

/** A script that opens its own WhatsApp connection exits in a test
 *  instance. */
export function exitIfTestInstance(instance: Instance, script: string): void {
  if (!instance.test) return;
  process.stderr.write(`whatsapp ${script}: refused, this is a test instance ([instance] test = true) and opens no WhatsApp connection\n`);
  process.exit(REFUSED_IN_TEST);
}
