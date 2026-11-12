# ADR-041 — Delete guard and write sandbox

Date: 2026-11-11
Status: accepted; implemented 2026-11-12 (both layers built and tested).
Installed nowhere: the operator installs the delete guard on each machine,
and the sandbox is off (`[sandbox] enabled = false`) until it is turned on
in the order of §3. What was built, and the decisions taken in the review
rounds, are in [ADR-041-implementation-notes.md](ADR-041-implementation-notes.md).

**Relates to:**
- [ADR-003](ADR-003-permissions.md) — extended. ADR-003 blocks `rm` through
  the `--disallowedTools` denylist and accepts `find -delete` as a known
  gap for v1. The delete guard covers `find -delete` and the other delete
  forms listed below, in every session on the machine, and the sandbox
  limits where any process a command starts can write.
- [ADR-020](ADR-020-architecture-hardening.md) — bot sessions are
  configured only through `SessionProfile`; each profile gets its own
  sandbox `allowWrite` list.
- [ADR-040](ADR-040-operator-approvals.md) — the guard's escalations are
  ADR-040 approval requests with ADR-040's routing. Both hooks use one
  request record, which holds the action hash and the dry-run manifest.
- ADR-046 ("what needs you") — lists open delete approvals with the other
  requests.

## Context

The operator's requirement: every action that deletes things runs a dry
run first, so that it cannot delete something it should not. It must be
enforced by code, not left to a session's habit. It applies on every
machine and in every session, bots included.

The decision was made after the harness classifier blocked an irreversible
`docker volume rm` in an operator session. The operator has also read
reports of agents that deleted large amounts of data through a badly
formed command.

A hook that reads Bash commands sees only what a session types. A Python
script or a build tool started by that command can delete files without
the hook seeing it. Two layers are needed: the hook shows the list of what
a command deletes before it runs, and the sandbox limits where any process
can delete.

## Decision

### 1. Layer 1 — the delete guard hook

1. A `PreToolUse` hook on Bash. It parses the command with a real shell
   parser. It does not use regular expressions on the command text.
2. It detects these delete forms:
   - `rm`, `rmdir`, `unlink`;
   - `find -delete` and `find -exec rm`;
   - `git clean`, `git reset --hard`, `git branch -D`,
     `git push --force` and `git push --delete`;
   - `docker rm`, `docker rmi`, `docker volume rm` and `docker … prune`;
   - `rsync --delete`;
   - `truncate`;
   - a `>` redirection onto an existing file;
   - SQL `DELETE` and `DROP` through `sqlite3` or `psql`;
   - overwrites, which lose data as a delete does (operator decision,
     2026-11-11): `mv` or `cp` onto an existing file or folder, `dd of=`
     onto an existing file, `sed -i` and other in-place edits, `git rm`,
     and `git stash drop` / `git stash clear`.
3. **First attempt.** The hook runs the dry run itself, with its own
   code only: it runs nothing the command names and writes nothing (its own
   glob expansion and `find`, read-only git, GET requests to the docker
   daemon's API, SQLite opened read-only, its own rsync comparison). It
   refuses the command and returns the exact list of what would be
   deleted, plus a single-use token bound to the session, the working
   folder, the command and the SHA-256 of the list.
4. **Second attempt.** The session runs the command again with
   `# delete-guard: <token>` at its end. The hook computes the list again
   and lets the command pass only if the token was issued for this
   session, folder, command and list less than 10 minutes ago; the token
   then is spent. To let a command run the hook prints nothing, so the
   normal permission flow still decides.
5. **Always to the operator**, even with a matching hash, when:
   - the list has more than 20 items; or
   - a path is outside the working folder, `/tmp` and Nucleus `memory/`;
     or
   - a path is a top-level folder: the home directory itself, the vault
     root, or the folder that holds the development repositories.

   This escalation is an ADR-040 approval request in the shared request
   record of ADR-040 §2. That record holds both the action hash of the
   resolved command (ADR-040 §2) and the dry-run manifest with its
   manifest hash. The one-time grant is used only when both match at
   execution: the command resolves to the approved action hash, and the dry
   run computed again gives the approved manifest hash. A changed list or a
   changed command needs a new approval.

   Routing follows ADR-040 §4 by where the delete comes from:
   - a delete from an interactive session the operator is working in: that
     session's chat first, WhatsApp after 10 minutes without an answer;
   - a delete from a bot, a task or a pipeline step: ADR-040's background
     route, the operator's WhatsApp DM and the dashboard at once.

   Every request is listed in the ADR-046 view.
6. **Commands the hook cannot analyse** are refused with a request to
   rewrite the command in a plain form. The refusal text recommends moving
   the files to the user's Trash folder instead of deleting them. "Cannot
   analyse" means the hook cannot tell whether the command deletes
   (operator decision, 2026-11-11):
   - a delete whose operands or redirection targets contain a variable or
     a command substitution;
   - a command name that is itself an expansion;
   - `eval`, `sh -c` or `bash -c` whose code is not a literal string (a
     literal string is parsed the same way as the outer command);
   - inline interpreter code (`python -c`, `node -e`, `perl -e`,
     `ruby -e`) that contains a delete or process-start call; inline code
     without such calls passes.

   Script files and build tools pass: what a program does is the
   sandbox's job (section 2).
7. **Distribution.** The hook is global: it runs on every machine and in
   every session, bots included. It is a standalone binary, `delete-guard`
   (crate `tools/hooks/delete-guard/`, wrapper `tools/hooks/delete-guard.sh`;
   `nucleus delete-guard hook|check` runs the same code), so a machine
   without a Nucleus build can use it. `tools/hooks/install-delete-guard.sh`
   copies the binary and the wrapper to `~/.local/share/nucleus/hooks/`,
   adds one entry to the user-level Claude Code settings file and writes the
   machine's configuration (`~/.config/nucleus/delete-guard.toml`: the
   allowed and protected folders, the `[approvals]` program). The hook is
   installed on every machine at once; the order of section 3 applies only
   to the sandbox.

### 2. Layer 2 — the write sandbox

Claude Code's sandboxed Bash (Seatbelt on macOS, bubblewrap on Linux)
limits writes for every process a command starts. Deleting is a write.
Writes are allowed only in the working folder, the temp folder, and the
paths in `sandbox.filesystem.allowWrite`.

- The hook shows the list of deleted items first. The sandbox decides
  where any process can delete.
- Not covered: deletes by a program inside the allowed folders. There, git
  history and the Trash are the protection.
- Cost: every legitimate write elsewhere needs an `allowWrite` entry: the
  vault, the cargo home folder, the npm global folder, `.nucleus/`, and
  Nucleus `memory/`. Bot sessions need a list per `SessionProfile`
  (ADR-020).
- Sessions that no launcher gives its own sandbox settings (a deep link,
  the desktop app, an IDE extension, a session started from bash) get a
  user-level fallback: the sandbox on, the working folder and the temp
  folder writable, and the deny list every profile has. The fallback holds
  no `allowWrite` list, so it widens no session.
- Agentic bot sessions start in the workspace, which Claude Code makes
  writable. Their profile denies every entry of the workspace root except
  `memory/`, `.nucleus/` and configured names, so their commands cannot
  change the source, the build output or the git repository.
- Each session gets its settings at launch (`--settings`): the Rust
  sessions from their `SessionProfile`, the WhatsApp sessions from the
  same binary's answer, the operator's terminal sessions from the `claude`
  function of `tools/claude-wrapper.zsh`
  (`~/.config/nucleus/sandbox/interactive.json`, written by
  `tools/sandbox/install-sandbox-settings.sh`). `nucleus sandbox
  settings|show|collect|doctor` renders the settings, shows a profile's
  lists, proposes `allowWrite` entries from the violations in the
  transcripts, and checks the machine.

### 3. Turning the sandbox on

The switch is `[sandbox] enabled` in `nucleus.toml` (default `false`;
while it is off every Nucleus session passes the sandbox off). It is
turned on in this order:

1. The operator's interactive sessions on the Mac, for one week, with
   `nucleus sandbox collect` gathering the `allowWrite` entries those
   sessions need (`[sandbox.extra_write]`).
2. Bot sessions, with per-profile lists. Tested in a bot session first,
   because global hooks and settings run in bot sessions too.
3. The homelab (`nucleus sandbox doctor` checks bubblewrap there).

### 4. Reminder commands

A reminder's condition watcher and fallback command (ADR-024, ADR-006) run
from the minute tick outside every sandbox. The tick runs one only when
`memory/reminder-commands.db` records its SHA-256, and the hashes of the
files it runs, under a MAC with the approvals key. A command set from the
operator's terminal is recorded at once. One set from any Claude session
(a bot, a task, a skill fire, the operator's own session) is stored with
the reminder and waits for an ADR-040 request of kind `reminder_command`,
which shows the exact command; Nucleus records it when the operator
approves. `reminders authorize --all-existing` records, from the
operator's terminal, the commands that existed before the store.

## Consequences

- Every delete form in the list takes two attempts: one that returns the
  list and one that runs it with the hash. A changed list in between is
  refused.
- Large deletes (more than 20 items), deletes outside the working folder,
  `/tmp` and `memory/`, and deletes of top-level folders wait for the
  operator through ADR-040.
- Sessions must write delete commands in a plain form the parser reads.
  `eval` constructs and inline code that delete are refused; script files
  are not inspected by the hook.
- With the sandbox on, processes started by a command cannot write outside
  the allowed folders. Each new place a session writes to needs an
  `allowWrite` entry first.
- A program that deletes inside an allowed folder is not stopped by
  either layer.

## Rejected alternatives

- **A dry run as a habit written in instructions.** The operator asked for
  enforcement; a habit depends on each session following it.
- **Matching delete commands with regular expressions.** The note requires
  a real shell parser; a pattern match misreads quoting, compound commands
  and redirections.
- **The hook alone.** Python scripts and build tools delete without the
  hook seeing it; the sandbox covers them.

## Decisions taken at build time (former open questions)

1. ADR-003's `Bash(rm *)` denylist entry is still in the bot profiles,
   next to the guard; whether the guard replaces it is not decided.
2. The session passes the token as a trailing comment,
   `# delete-guard: <token>`; it counts only when the command parses to the
   same syntax tree with and without it.
3. The allowed and protected folders are configured per machine in
   `~/.config/nucleus/delete-guard.toml`, outside committed files. The home
   folder is always protected.
4. Every hash is SHA-256: the manifest hash over the sorted list lines, the
   action hash over the tool name, the working folder, the session id and
   the command (the same action hash as ADR-040).
5. Sessions that no launcher covers get the user-level fallback (§2):
   `[sandbox] user_fallback = true`.
6. Agentic sessions keep the workspace as their working folder, with the
   denies of §2.

Still open: footnote 1, the sandbox's network side (bot commands that use tmux, the
docker socket or a local HTTP server may need `network` entries per
profile), and the other points under "Open questions" in the
implementation notes.

## Verification

- Parser, unit: each delete form in section 1.2 is detected, including
  inside compound commands, pipelines and subshells; non-delete commands
  pass; each "cannot analyse" case of section 1.6 is refused with the
  rewrite request and the Trash recommendation; inline code without delete
  or process-start calls and script files pass.
- Dry run, unit with temporary folders, a test git repository, a test
  SQLite database and fake docker output: the first attempt returns the
  exact list and its hash; the second attempt with the same hash passes;
  a file added between the attempts changes the list and the command is
  refused.
- Escalation: 21 items, a path outside the working folder, `/tmp` and
  `memory/`, and each top-level folder create an ADR-040 request even with
  a matching hash; the grant allows only the approved command with the
  approved list once; the same command with a changed list, and a
  different command with the same list, are refused.
- Escalation routing: an escalated delete from an interactive session goes
  to its chat, and to WhatsApp after 10 minutes without an answer; an
  escalated delete from a bot session, a task or a pipeline step goes to
  WhatsApp and the dashboard at once.
- Install script: running it twice leaves one hook entry in the
  user-level settings file.
- Bot session (opt-in, `nucleus-test-*` tmux session): before the hook is
  installed on a machine, it is tested in a bot session; a delete there
  goes through both attempts, and an escalated delete reaches WhatsApp
  through ADR-040.
- Sandbox: at each step of §3, a command that writes outside the
  allowed folders fails, a write into an `allowWrite` path succeeds, and a
  Python script that deletes outside the allowed folders fails. Each bot
  profile is tested with its own list in a bot session before step 2 of §3
  is turned on.
