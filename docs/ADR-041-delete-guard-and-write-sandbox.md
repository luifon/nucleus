# ADR-041 — Delete guard and write sandbox

Date: 2026-11-11

Status: the delete guard is active. On 2026-12-05 the operator removed the
session write sandbox and reminder-command authorization.

## Context

The operator's requirement: every action that deletes things runs a dry
run first, so that it cannot delete something it should not. It must be
enforced by code, not left to a session's habit. It applies on every
machine and in every session, bots included.

The decision was made after the harness classifier blocked an irreversible
`docker volume rm` in an operator session. The operator has also read
reports of agents that deleted large amounts of data through a badly
formed command.

## Decision

### The delete guard hook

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
5. **Commands the hook cannot analyse** are refused with a request to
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

   Script files and build tools pass. The guard analyzes the command text.
6. **Distribution.** The hook is global: it runs on every machine and in
   every session, bots included. It is a standalone binary, `delete-guard`
   (crate `tools/hooks/delete-guard/`, wrapper `tools/hooks/delete-guard.sh`;
   `nucleus delete-guard hook|check` runs the same code), so a machine
   without a Nucleus build can use it. `tools/hooks/install-delete-guard.sh`
   copies the binary and the wrapper to `~/.local/share/nucleus/hooks/`
   and adds one entry to the user-level Claude Code settings file. The
   guard no longer reads `~/.config/nucleus/delete-guard.toml`.

7. **Reminder commands.** The parser reads the shell command supplied to
   `nucleus reminders add --condition` or `--fallback-cmd`. A deletion it can
   list uses the same single-use token flow when the reminder is scheduled.
   2026-12-09 (ADR-052, tenth round): removed. `nucleus reminders add` no
   longer exists, and the guard judges a `nucleus` command like any other:
   a quoted argument is text, not shell code.

## Consequences

- Every delete form in the list takes two attempts: one that returns the
  list and one that runs it with the hash. A changed list in between is
  refused.
- Sessions must write delete commands in a plain form the parser reads.
  `eval` constructs and inline code that delete are refused; script files
  are not inspected by the hook.
- A program that deletes inside an allowed folder is not stopped by
  the hook.

## Rejected alternatives

- **A dry run as a habit written in instructions.** The operator asked for
  enforcement; a habit depends on each session following it.
- **Matching delete commands with regular expressions.** The note requires
  a real shell parser; a pattern match misreads quoting, compound commands
  and redirections.
## Decisions taken at build time (former open questions)

1. ADR-003's `Bash(rm *)` denylist entry is still in the bot profiles,
   next to the guard; whether the guard replaces it is not decided.
2. The session passes the token as a trailing comment,
   `# delete-guard: <token>`; it counts only when the command parses to the
   same syntax tree with and without it.
## Verification

- Parser, unit: each delete form in section 1.2 is detected, including
  inside compound commands, pipelines and subshells; non-delete commands
  pass; each "cannot analyse" case of section 1.5 is refused with the
  rewrite request and the Trash recommendation; inline code without delete
  or process-start calls and script files pass.
- Dry run, unit with temporary folders, a test git repository, a test
  SQLite database and fake docker output: the first attempt returns the
  exact list and its hash; the second attempt with the same hash passes;
  a file added between the attempts changes the list and the command is
  refused.
- Install script: running it twice leaves one hook entry in the
  user-level settings file.
- A large, outside, or top-level delete with a complete target list uses
  the same token flow. The guard refuses when it cannot list every target.
