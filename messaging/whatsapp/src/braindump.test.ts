import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {
  localToday,
  applyPlan,
  buildPlanPrompt,
  summarizeVault,
  VAULT_SEARCH_CMD,
  VAULT_SEARCH_TOOL,
  type CaptureOp,
} from "./braindump.js";
import { ChatSessionStore, PendingPlansStore } from "./db.js";
import type { Config } from "./config.js";

function tmpVault(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "braindump-test-"));
  for (const b of ["0-Inbox", "2-Daily-Notes", "5-Resources"]) {
    fs.mkdirSync(path.join(dir, b), { recursive: true });
  }
  return dir;
}

function seedPlan(dbPath: string, ops: CaptureOp[]): { store: PendingPlansStore; planId: string } {
  // ChatSessionStore's constructor creates the pending_plans table.
  new ChatSessionStore(dbPath);
  const store = new PendingPlansStore(dbPath);
  const planId = store.insert({
    chatId: "test@chat",
    captureText: "irrelevant",
    inputKind: "voice",
    opsJson: JSON.stringify(ops),
    summary: "test plan",
    confidence: 0.9,
  });
  return { store, planId };
}

test("localToday returns an ISO YYYY-MM-DD date", () => {
  assert.match(localToday(), /^\d{4}-\d{2}-\d{2}$/);
});

test("modify patch re-dates a daily note: filename + synced frontmatter, old file absent", () => {
  const vault = tmpVault();
  const dbPath = path.join(vault, ".test.db");
  const op: CaptureOp = {
    op: "create",
    bucket: "2-Daily-Notes",
    filename: "2026-06-05.md",
    body: "---\ncreated: 2026-06-05\nsource: whatsapp-braindump\ntags: [daily]\n---\n\n# 2026-06-05 — log\n\nfoo\n",
    createsSubfolder: false,
    reason: "daily note",
  };
  const { store, planId } = seedPlan(dbPath, [op]);
  const config = { vaultPath: vault } as unknown as Config;

  const outcome = applyPlan(planId, [1], store, config, [{ id: 1, filename: "2026-06-04.md" }]);

  assert.equal(outcome.ops[0].status, "ok");
  assert.equal(outcome.ops[0].resultPath, "2-Daily-Notes/2026-06-04.md");
  assert.ok(!fs.existsSync(path.join(vault, "2-Daily-Notes/2026-06-05.md")), "stale-dated file must not exist");
  const written = fs.readFileSync(path.join(vault, "2-Daily-Notes/2026-06-04.md"), "utf-8");
  assert.match(written, /created: 2026-06-04/, "frontmatter created must be re-synced");
  assert.ok(!written.includes("created: 2026-06-05"), "old created date must be gone");

  // Patched ops are persisted back for audit.
  const persisted = JSON.parse(store.get(planId)!.opsJson) as CaptureOp[];
  assert.equal((persisted[0] as Extract<CaptureOp, { op: "create" }>).filename, "2026-06-04.md");

  fs.rmSync(vault, { recursive: true, force: true });
});

test("modify patch retargets a create op's bucket", () => {
  const vault = tmpVault();
  const dbPath = path.join(vault, ".test.db");
  const op: CaptureOp = {
    op: "create",
    bucket: "0-Inbox",
    filename: "note.md",
    body: "---\ncreated: 2026-06-04\n---\n\nbody\n",
    createsSubfolder: false,
    reason: "misc",
  };
  const { store, planId } = seedPlan(dbPath, [op]);
  const config = { vaultPath: vault } as unknown as Config;

  const outcome = applyPlan(planId, [1], store, config, [{ id: 1, bucket: "5-Resources" }]);

  assert.equal(outcome.ops[0].status, "ok");
  assert.equal(outcome.ops[0].resultPath, "5-Resources/note.md");
  assert.ok(fs.existsSync(path.join(vault, "5-Resources/note.md")));
  assert.ok(!fs.existsSync(path.join(vault, "0-Inbox/note.md")));

  fs.rmSync(vault, { recursive: true, force: true });
});

test("empty patches behaves exactly like plain apply", () => {
  const vault = tmpVault();
  const dbPath = path.join(vault, ".test.db");
  const op: CaptureOp = {
    op: "create",
    bucket: "0-Inbox",
    filename: "plain.md",
    body: "---\ncreated: 2026-06-04\n---\n\nbody\n",
    createsSubfolder: false,
    reason: "misc",
  };
  const { store, planId } = seedPlan(dbPath, [op]);
  const config = { vaultPath: vault } as unknown as Config;

  const outcome = applyPlan(planId, [1], store, config);

  assert.equal(outcome.ops[0].status, "ok");
  assert.equal(outcome.ops[0].resultPath, "0-Inbox/plain.md");

  fs.rmSync(vault, { recursive: true, force: true });
});

test("plan prompt points the planner at vault search before CREATE (ADR-035)", () => {
  const prompt = buildPlanPrompt("capture text", "text", "/vault", "/vault/\n  0-Inbox/", "2026-01-01");
  assert.ok(prompt.includes(`${VAULT_SEARCH_CMD} <2-4 distinctive words>`));
  assert.ok(prompt.includes("VAULT STRUCTURE (truncated"));
  // The pre-approval covers exactly the command the prompt names.
  assert.equal(VAULT_SEARCH_TOOL, `Bash(${VAULT_SEARCH_CMD}:*)`);
});

// The vault's naming rule of 2026-12-10 (CLAUDE.md Rule 9): a folder's list
// note is "<folder words> index.md"; the brain dump never creates README.md
// or index.md and never a second list note in one folder.
test("a create to README.md or index.md writes the folder's list note", () => {
  const vault = tmpVault();
  const dbPath = path.join(vault, ".test.db");
  fs.writeFileSync(path.join(vault, "0-Inbox/README.md"), "# Inbox\n");
  fs.writeFileSync(path.join(vault, "5-Resources/Resources index.md"), "# Resources\n");
  const create = (bucket: string, filename: string, createsSubfolder = false): CaptureOp => ({
    op: "create",
    bucket,
    filename,
    body: "---\ncreated: 2026-06-04\n---\n\n- [[a]]\n",
    createsSubfolder,
    reason: "list",
  });
  const ops: CaptureOp[] = [
    create("5-Resources/Side-Work", "README.md", true),
    create("0-Inbox", "index.md"),
    create("5-Resources", "Atomic Resources index.md"),
    create("2-Daily-Notes", "INDEX.md"),
  ];
  const { store, planId } = seedPlan(dbPath, ops);
  const config = { vaultPath: vault } as unknown as Config;

  const outcome = applyPlan(planId, "all", store, config);

  assert.deepEqual(
    outcome.ops.map((o) => [o.status, o.resultPath]),
    [
      ["ok", "5-Resources/Side-Work/Side Work index.md"],
      ["ok", "0-Inbox/README.md"],
      ["ok", "5-Resources/Resources index.md"],
      ["ok", "2-Daily-Notes/Daily Notes index.md"],
    ],
  );
  assert.ok(!fs.existsSync(path.join(vault, "0-Inbox/index.md")));
  assert.ok(!fs.existsSync(path.join(vault, "5-Resources/Atomic Resources index.md")));
  assert.match(fs.readFileSync(path.join(vault, "0-Inbox/README.md"), "utf-8"), /appended/);

  fs.rmSync(vault, { recursive: true, force: true });
});

test("a move to a list-note name never makes a second list note", () => {
  const vault = tmpVault();
  const dbPath = path.join(vault, ".test.db");
  fs.writeFileSync(path.join(vault, "0-Inbox/a.md"), "a\n");
  fs.writeFileSync(path.join(vault, "0-Inbox/b.md"), "b\n");
  fs.writeFileSync(path.join(vault, "5-Resources/Resources index.md"), "# Resources\n");
  const move = (fromPath: string, toBucket: string): CaptureOp => ({
    op: "move",
    fromPath,
    toBucket,
    toFilename: "README.md",
    createsSubfolder: false,
    reason: "list",
  });
  const { store, planId } = seedPlan(dbPath, [move("0-Inbox/a.md", "5-Resources"), move("0-Inbox/b.md", "2-Daily-Notes")]);
  const config = { vaultPath: vault } as unknown as Config;

  const outcome = applyPlan(planId, "all", store, config);

  assert.equal(outcome.ops[0].status, "rejected");
  assert.match(outcome.ops[0].rejection ?? "", /Resources index\.md/);
  assert.ok(fs.existsSync(path.join(vault, "0-Inbox/a.md")));
  assert.equal(outcome.ops[1].resultPath, "2-Daily-Notes/Daily Notes index.md");

  // A README renamed inside its folder to the new name is a move, not a
  // second list note.
  fs.writeFileSync(path.join(vault, "0-Inbox/README.md"), "# Inbox\n");
  const rename: CaptureOp = {
    op: "move",
    fromPath: "0-Inbox/README.md",
    toBucket: "0-Inbox",
    toFilename: "Inbox index.md",
    createsSubfolder: false,
    reason: "rename",
  };
  const second = seedPlan(path.join(vault, ".test2.db"), [rename]);
  const renamed = applyPlan(second.planId, "all", second.store, config);
  assert.equal(renamed.ops[0].resultPath, "0-Inbox/Inbox index.md");
  assert.ok(!fs.existsSync(path.join(vault, "0-Inbox/README.md")));

  fs.rmSync(vault, { recursive: true, force: true });
});

test("the plan prompt names the new list notes and the vault summary leaves them out", () => {
  const prompt = buildPlanPrompt("capture text", "text", "/vault", "/vault/\n  0-Inbox/", "2026-01-01");
  assert.ok(prompt.includes("Inbox index.md"), prompt);
  assert.match(prompt, /never name a\s+new note README\.md or index\.md/);
  assert.ok(!/README\.md in each bucket/.test(prompt));
  const vault = tmpVault();
  fs.writeFileSync(path.join(vault, "0-Inbox/Inbox index.md"), "# Inbox\n");
  fs.writeFileSync(path.join(vault, "0-Inbox/README.md"), "# Inbox\n");
  fs.writeFileSync(path.join(vault, "0-Inbox/capture.md"), "x\n");
  const summary = summarizeVault(vault);
  assert.ok(summary.includes("capture.md") && !summary.includes("index.md") && !summary.includes("README"), summary);
  // A note whose name only ends in "index", and a bare index.md (as on
  // main), are listed.
  fs.writeFileSync(path.join(vault, "0-Inbox/Database index.md"), "# Database\n");
  fs.writeFileSync(path.join(vault, "0-Inbox/index.md"), "# Index\n");
  const more = summarizeVault(vault);
  assert.ok(more.includes("Database index.md") && more.includes("    index.md") && !more.includes("Inbox index.md"), more);
  fs.rmSync(vault, { recursive: true, force: true });
});

test("an ordinary note whose name ends in index is never taken for the list note", () => {
  const vault = tmpVault();
  fs.writeFileSync(path.join(vault, "0-Inbox/Database index.md"), "# Database\n");
  fs.mkdirSync(path.join(vault, "5-Resources/Ideas"));
  fs.writeFileSync(path.join(vault, "5-Resources/Ideas/Nucleus Ideas index.md"), "# N\n");
  fs.writeFileSync(path.join(vault, "5-Resources/Ideas/Lastro Ideas index.md"), "# L\n");
  const create = (bucket: string, filename: string): CaptureOp => ({
    op: "create",
    bucket,
    filename,
    body: "---\ncreated: 2026-06-04\n---\n\nText.\n",
    createsSubfolder: false,
    reason: "test",
  });
  const config = { vaultPath: vault } as unknown as Config;
  const run = (db: string, ops: CaptureOp[]) => {
    const { store, planId } = seedPlan(path.join(vault, db), ops);
    return applyPlan(planId, "all", store, config).ops;
  };

  const first = run(".a.db", [create("0-Inbox", "README.md")]);
  assert.equal(first[0].resultPath, "0-Inbox/Inbox index.md");
  assert.equal(fs.readFileSync(path.join(vault, "0-Inbox/Database index.md"), "utf-8"), "# Database\n");
  const second = run(".b.db", [create("0-Inbox", "Database index.md")]);
  assert.equal(second[0].resultPath, "0-Inbox/Database index.md");
  assert.doesNotMatch(fs.readFileSync(path.join(vault, "0-Inbox/Inbox index.md"), "utf-8"), /appended/);
  const third = run(".c.db", [create("5-Resources/Ideas", "index.md"), create("0-Inbox", "keep.md")]);
  assert.equal(third[0].status, "rejected");
  assert.match(third[0].rejection ?? "", /more than one list note/);
  assert.ok(!fs.existsSync(path.join(vault, "5-Resources/Ideas/index.md")));
  assert.equal(fs.readFileSync(path.join(vault, "5-Resources/Ideas/Nucleus Ideas index.md"), "utf-8"), "# N\n");

  fs.rmSync(vault, { recursive: true, force: true });
});
