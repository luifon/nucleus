# ADR-041 implementation notes — layer 1, the delete guard hook

Status: built, not installed. These notes are merged into ADR-041
("Implementation notes" and "Verification") when the ADR is accepted.
Layer 2 (the write sandbox) is not part of this change.

## What was built

| Part | Path |
|---|---|
| Library crate: parser walk, dry runs, policy, decision | `tools/hooks/delete-guard/` |
| Subcommand `nucleus delete-guard hook` / `check` | `nucleus/src/main.rs` |
| Hook wrapper (the command in the settings file) | `tools/hooks/delete-guard.sh` |
| Installer for the user-level settings file | `tools/hooks/install-delete-guard.sh` |
| Installer tests (temporary settings files only) | `tools/tests/test-install-delete-guard.sh` |

`nucleus delete-guard hook` reads the PreToolUse JSON on stdin. To let a
command run it prints nothing and exits 0; the normal permission flow (auto
mode, the classifier, the ADR-003 denylist) then decides as before. It never
answers `allow`, because that would skip the normal flow. To refuse, it
prints a `permissionDecision: "deny"` object whose reason holds the list, the
token or the rewrite request. `nucleus delete-guard check --cwd <dir> --
<command>` gives the same decision from a terminal.

## Why a subcommand of `nucleus`, with its own crate

- The `nucleus` binary already exists on every Nucleus machine, is signed
  with a stable identity and is rebuilt by `tools/build.sh` (ADR-030). A
  second executable would need its own signing and installation.
- A compiled binary starts in a few milliseconds. The hook runs before every
  Bash call of every session, bots included.
- The tests run the same parser and the same dry-run code as the hook.
- The code is a separate library crate, so its tests build without the rest
  of the workspace. A standalone binary for a machine without Nucleus (for
  example the homelab, ADR-041 §3) can be added later from the same crate.
- The subcommand is dispatched before logging is set up and never logs,
  because its stdout is the hook's answer.
- The wrapper turns every failure into exit status 2, which refuses the
  command. Claude Code treats any other non-zero status as a non-blocking
  error and runs the command anyway. A missing binary also refuses every
  Bash command, so the binary must be built before the hook is installed.

## Shell parser

`brush-parser` 0.4, the parser of the brush shell. Checked on crates.io on
2026-11-11:

| Crate | Result |
|---|---|
| `brush-parser` | Chosen. Bash grammar (`[[ ]]`, process substitution, here-strings, `$'…'`, extglob) and a word parser that splits a word into quoted text, escapes, tildes, parameter expansions and command substitutions. Maintained as part of a shell that runs the bash test suites. |
| `yash-syntax` | POSIX grammar only: bash forms that sessions type (`[[ ]]`, `<(…)`, `<<<`) do not parse. Async API. |
| `conch-parser` | No release since 2018. |
| `tree-sitter-bash` | Needs a C build step and gives a concrete syntax tree without word semantics (no quote removal, no expansion pieces). |
| `shell-words` | Splits words only; no grammar for lists, pipelines or redirections. |

Claude Code runs commands with the user's shell, which is zsh on macOS. A
command that uses zsh-only syntax does not parse with the bash grammar and is
refused with a request to write it in plain bash syntax.

## Token, hashes and the second attempt

- **Manifest**: one line per item (`file <path>`, `dir <path>`, `absent
  <path>`, `truncate <path> (…)`, `branch <name> at <sha>`, `row <db> <table>
  rowid=<n>`, …), sorted, duplicates removed. **Manifest hash**: SHA-256 of
  the lines.
- **Token**: the first 16 hex digits of SHA-256 over a version string, the
  session's working folder, the command without the token comment, and the
  manifest hash. The token binds the command text as well as the list: a
  changed command gets a new list and a new token.
- **Action hash** (the ADR-040 request record): SHA-256 over the tool name,
  the working folder, the session id and the command.
- **How the session passes the token** (ADR-041 open question 2): as a
  comment at the end of the command, `# delete-guard: <token>`, on the same
  line or on its own line. A comment does not change what runs. The guard
  counts it only when the command parses to the same syntax tree with and
  without it, so the same text inside a string or a heredoc is not a token.
- A wrong token, or a token whose list or command changed, is refused with
  the new list and a new token.

## Delete forms and their dry runs

| Form | Dry run |
|---|---|
| `rm` (`-r`, `-d`, `--`, options after operands) | Glob expansion like the shell (hidden files need a literal dot; a glob without a match stays literal), then every entry of each tree without following symlinks. An operand that does not exist is listed as `absent`. A folder without `-r` is not listed (rm refuses it). |
| `rmdir`, `rmdir -p` | Empty folders, and each parent of the written path that becomes empty. |
| `unlink` | The file. |
| `find … -delete`, `-exec`/`-execdir rm|rmdir|unlink … ;`/`+` | `find` with the same arguments, `-depth` added for `-delete`, each delete action replaced by `-print0`, and other printing actions by `-true`. `-exec rm -r` lists the contents of each path found. `-ok`, `-fprint*` and another `-exec` next to the delete are refused, because the dry run would run them. |
| `… \| xargs rm|rmdir|unlink`, `xargs rm < file`, `xargs -a` | The earlier pipeline stages are run when they are read-only programs (`find` without actions, `ls`, `cat`, `echo`, `printf`, `grep`, `rg`, `head`, `tail`, `sort`, `uniq`, `cut`, `tr`, `git ls-files`, `git diff --name-only`); their output is split the way xargs splits it (`-0`, `-d`, `-I`, `-E`, quotes). `xargs` that passes names to another deleting command (`git branch -D`, `docker rm`, …) is refused. |
| `git clean` | `git clean -n` with the same options (`-f` removed); folders are listed with their contents. A command that is already `-n` passes. |
| `git reset --hard [<commit>]` | `git diff --name-only <commit>` (changes lost), untracked files the target tree overwrites, and `git rev-list <commit>..HEAD` (commits that leave the branch). |
| `git branch -D`, `-d -f` | Each branch with its commit. |
| `git push --force`, `-f`, `--force-with-lease`, `+ref`, `--delete`, `:ref`, `--mirror`, `--prune` | Not run (it would contact the remote). The target is a remote repository: always the operator. |
| `docker rm`, `container rm`, `rmi`, `image rm`, `volume rm` | `docker … inspect` per name. Volumes (also the anonymous volumes of `rm -v`) are outside every folder: always the operator. |
| `docker container|image|network|volume prune` | The matching `docker … ls` with the prune's filters. `image prune -a`, `builder prune` and the build cache of `system prune` cannot be listed: the operator. |
| `rsync --delete*` | `rsync --dry-run --itemize-changes`, the `*deleting` lines. A remote end and `--remove-source-files`: the operator. |
| `truncate` | Each existing file with content. |
| `>`, `>|`, `&>`, `n>`, `>&file` onto an existing file | The file, when it is a regular file with content. `>>`, `/dev/*` and new or empty files pass. |
| `sqlite3` with `DELETE`, `DROP`, `TRUNCATE` (argument, `-cmd`, `-init`, heredoc, here-string, `< file`, `echo`/`cat` pipe) | `sqlite3 -readonly -safe`: the rowid of every row a simple `DELETE … WHERE …` deletes; `DROP TABLE` with its row count; `DROP INDEX|VIEW|TRIGGER`. A table with triggers or `ON DELETE` actions, `ORDER BY`/`LIMIT`/`WITH`, and other statement forms: the operator. `.read`, `.shell`, `.system` and similar dot-commands are refused. |
| `psql` with `DELETE`, `DROP`, `TRUNCATE` | Not connected: the rows are on a database server, always the operator. `\i` and `\!` are refused. |

The walk covers `&&`, `||`, `;`, pipelines, `&`, subshells, brace groups,
`if`/`while`/`until`/`for`/`case`, function bodies, `$(…)` and backticks at
any quoting depth, process substitutions, expanding heredocs, and the code of
`sh|bash|zsh|dash|ksh -c '…'`, `eval '…'` and shell heredocs when it is
literal. `cd` and `pushd` with a literal folder change the folder for the
rest of the list; a subshell or pipeline stage keeps its own. The wrappers
`sudo`, `doas`, `env`, `command`, `builtin`, `exec`, `nohup`, `time`,
`nice`, `timeout` and `stdbuf`, a path to the program (`/bin/rm`), quoting
of the name (`\rm`, `"rm"`) and Homebrew's `g` prefix (`grm`, `gfind`) are
resolved.

`TRUNCATE` is not in the ADR's list; it is included because it deletes every
row of a table.

## When a delete goes to the operator

Every case below goes to `approval::operator_approval`, the one integration
point for ADR-040. It receives the shared request record (session, working
folder, command, action hash, manifest, manifest hash, reasons). It grants
nothing until ADR-040 is built: the guard refuses the command, with or
without a token, and the text names each case and says that operator
approval (ADR-040) is required.

- **More than 20 items.** Every entry counts, the contents of a deleted
  folder included.
- **Outside the allowed folders.** Allowed: the session's working folder (the
  hook input's `cwd`), `/tmp`, and the `allowed` folders of the machine's
  configuration (the installer adds this checkout's `memory/`). Paths are
  compared with the parent folder resolved through symlinks and the last
  component as written, because `rm` removes a symlink itself. A git branch
  or commit counts as being in its repository's folder.
- **A protected top-level folder.** The home folder always, and the
  `protected` folders of the configuration (the vault root, the repositories
  folder). A path that is a protected folder or contains one counts; a file
  inside a protected folder does not.
- **Targets outside every folder**: a destructive push, a remote rsync end,
  a database server, docker volumes.
- **Parts the dry run cannot list exactly**: see the table above, a `find`
  or `git` dry run that fails, a listing over 100 000 entries.
- **No configuration on the machine** (ADR-041 open question 3): the file
  is `~/.config/nucleus/delete-guard.toml` (or
  `$NUCLEUS_DELETE_GUARD_CONFIG`), outside every repository, written by the
  installer. Without a valid file every delete goes to the operator.

## Commands the guard cannot read (ADR-041 §1.6)

This is the coordinator's reading of §1.6, pending the operator's
confirmation. Refusing every inline program and every script would block
ordinary sessions before the layer-2 sandbox exists, so the guard refuses
only what stops it from telling whether the command deletes:

1. A delete form whose operands, or a `>` redirection whose target, contain
   a variable, a command substitution, arithmetic, brace expansion, an
   extended glob or `$'…'` quoting.
2. A command name that is itself an expansion (`$CMD x`).
3. `eval`, `sh -c`, `bash -c` (and the other shells) whose code is not a
   literal string. Literal code is parsed with the same parser and walked.
4. Inline interpreter code (`python -c`, `python -` with a heredoc, `node
   -e|-p`, `perl -e|-E`, `ruby -e`), scanned for delete or process-start
   names (for example `os.remove`, `os.unlink`, `shutil.rmtree`,
   `shutil.move`, `Path.unlink`, `os.system`, `subprocess`, `fs.rmSync`,
   `child_process`, perl and ruby `unlink`, backticks, `File.delete`,
   `FileUtils.*`). The command is refused only when one is present.
5. Running a script file or a build tool passes. Scripts, build tools and
   inline code without a matched name are not covered until the sandbox is
   rolled out.

Also refused: a command the bash grammar cannot parse, `xargs` whose names
come from the caller's input or from a program outside the read-only list,
and a `cd` to a folder the guard cannot resolve followed by a delete. Every
refusal asks for a plain form and recommends moving files to the Trash.

## Known gaps

- The dry run reads the file system before the command starts. A command
  that creates files and deletes them in the same command is listed by what
  exists before it runs; operands that do not exist yet are listed as
  `absent`. Files that change between the second attempt's check and the
  moment the command runs are not seen.
- Forms not in the ADR's list pass: `mv` and `cp` onto existing files,
  `tee` without `-a`, `dd`, `shred`, `sed -i`, `git rm`, `git checkout --`,
  `git restore`, `git stash drop|clear`, `git worktree remove`, `git reset
  --keep|--merge`, `docker compose down -v`, `docker network rm`, `podman`,
  `INSERT OR REPLACE`, and the file that `find -fprint` truncates.
- Aliases, shell functions defined outside the command, and git aliases are
  not resolved.
- `for f in …; do rm "$f"; done` is refused (loop variable); the plain form
  is `rm <the same globs>`.
- The inline-code check is a list of names, not a parser of each language.
- `docker volume prune` lists all dangling volumes; recent docker versions
  remove only the anonymous ones by default, so the list can be longer than
  what is removed. A docker daemon that does not answer makes containers and
  images show as `absent`.
- `find` that exits with an error (for example a missing start folder) and
  `git` outside a repository go to the operator.
- Each dry-run program has 20 seconds; the hook entry has a 60-second limit.
- Not tested on Linux yet (the homelab); the Trash hint names
  `~/.local/share/Trash/files` there.
- ADR-041 open question 1 (whether ADR-003's `Bash(rm:*)` denylist entry
  stays) is not decided by this change.

## Verification done

- `cargo test -p delete-guard`: 31 tests. Detection of each form (quoting,
  `&&`/`;`/`||` chains, subshells, substitutions, `bash -c`, `eval`, shell
  heredocs, `xargs rm` with several producers, `find -exec rm {} +` and
  `\;`, globs, `--` operands, `>` truncation of existing files); exact
  lists against real files under `/tmp`, a real git repository, real
  `rsync` and a real SQLite database, and recorded docker output; token
  match, a file added between attempts, a changed command and a wrong token;
  21 items, a path outside the working folder, a branch in a repository
  outside it, the home folder and a configured protected folder (each also
  with a token); no configuration; unreadable commands with the rewrite
  request and the Trash hint; harmless commands that pass.
- `tools/tests/test-install-delete-guard.sh`: 7 cases against temporary
  settings files: a new file, a second run (one entry, file unchanged),
  existing hooks and keys kept, invalid JSON not changed, an existing
  configuration not changed, `--uninstall`, a relative folder refused.
- A live check through the installed command (`delete-guard.sh` read back
  from a temporary settings file written by the installer) with PreToolUse
  JSON as Claude Code sends it, in a scratch folder under `/tmp`.

## Verification not done yet

- The bot-session test (`nucleus-test-*`) before installation, with the
  operator present.
- Everything that depends on ADR-040: requests, grants, routing to the
  session's chat, WhatsApp and the dashboard, the ADR-046 view.
