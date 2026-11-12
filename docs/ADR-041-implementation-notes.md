# ADR-041 implementation notes

Layer 1, the delete guard hook: built, not installed (this part of the
notes, up to "Layer 2 — the write sandbox"). Layer 2: built and tested,
turned on nowhere (the section "Layer 2 — the write sandbox" at the end).
These notes are merged into ADR-041 ("Implementation notes" and
"Verification") when the ADR is accepted.

The second revision follows an adversarial review of the first commit. The
design rules it applies, and the findings each one answers, are in "Design
rules" below. The third revision (2026-11-11) adds overwrites (ADR-041 §1.2,
operator decision of 2026-11-11; see "Overwrites and their dry runs") and
makes the guard pass on Linux (see "Linux").

## What was built

| Part | Path |
|---|---|
| Library crate: parser walk, dry runs, policy, decision, tokens | `tools/hooks/delete-guard/` |
| Standalone binary `delete-guard` (the one the hook runs) | `tools/hooks/delete-guard/src/main.rs` |
| Subcommand `nucleus delete-guard hook` / `check` (same code) | `nucleus/src/main.rs` |
| Hook wrapper | `tools/hooks/delete-guard.sh` |
| Installer | `tools/hooks/install-delete-guard.sh` |
| Installer and wrapper tests (temporary files only) | `tools/tests/test-install-delete-guard.sh` |

`delete-guard hook` reads the PreToolUse JSON on stdin. To let a command run
it prints nothing and exits 0; the normal permission flow (auto mode, the
classifier, the ADR-003 denylist) then decides as before. It never answers
`allow`, because that would skip the normal flow. To refuse, it prints a
`permissionDecision: "deny"` object whose reason holds the list, the token or
the rewrite request. `delete-guard check --cwd <dir> --session <id> --
<command>` gives the same decision from a terminal.

## Design rules

1. **The dry run runs nothing the command names and writes nothing** (H3).
   Lists come from the guard's own code: file system reads; its own `find`
   (`find.rs`, name tests through the C library's `fnmatch(3)`); its own
   versions of the programs that feed `xargs` or a shell (`emulate.rs`);
   read-only git (`gitro.rs`); GET requests to the docker daemon's API
   (`docker.rs`); SQLite files opened read-only by the guard's library; its
   own rsync comparison. Where a list cannot be produced without running
   something, the delete goes to the operator.
2. **Paths are resolved before listing and policy** (H2). The folder part of
   every path is resolved through symlinks the way the kernel resolves it
   (`..` after a link goes to the target's parent), a trailing `/` follows a
   final link, and truncation follows it always. The list and the folder
   checks use the real path; a line shows the written path too when the two
   differ: `dir /real/target (written as /work/olink)`.
3. **When the guard is not certain what the shell will do, it refuses**
   (H1, H4–H13, M2, M5, M6). See "Commands the guard refuses".
4. **Tokens are issued, bound, single-use and expire** (M1, M3). See
   "Tokens".
5. **The time is bounded and a timeout refuses** (H14). See "Time limits".
6. **The hook does not depend on a checkout** (H15). See "Installation".
7. **GNU xargs with empty input** (M4): `xargs CMD operands` lists the fixed
   operands when the input is empty, on every platform, unless `-r` is given.

## Why a standalone binary, and the `nucleus` subcommand

- The hook runs before every Bash call of every session, bots included; a
  compiled binary starts in a few milliseconds.
- The installer copies the `delete-guard` binary of this crate next to the
  wrapper. It does not depend on a Nucleus build or on a checkout, and a
  machine without Nucleus (the homelab, ADR-041 §3) can use it.
- `nucleus delete-guard` runs the same library, for terminals where the
  `nucleus` binary is at hand. Neither logs: stdout is the hook's answer.

## Shell parser and dialect

`brush-parser` 0.4, the parser of the brush shell (bash grammar). Checked on
crates.io on 2026-11-11 against `yash-syntax` (POSIX only), `conch-parser`
(no release since 2018), `tree-sitter-bash` (no word semantics) and
`shell-words` (no grammar).

Claude Code runs Bash commands with the user's shell, which is zsh on this
Mac. The guard parses with the bash grammar and handles the zsh forms that
bash's grammar accepts with another meaning:

| Form | Handling |
|---|---|
| `=cmd` (zsh expands it to the command's path) | refused in any word that must be literal |
| `noglob`, `nocorrect`, `-` (precommand modifiers) | wrappers; under `noglob` words are not glob-expanded |
| `repeat N cmd` | the command is walked as a loop |
| `**/` | recursive, as in zsh (bash without `globstar` deletes a subset) |
| `***/` | refused (follows symlinked folders) |
| `setopt`, `unsetopt`, `shopt`, `emulate`, `set` with options other than `-e -u -x -v -C -h` / `-o pipefail|errexit|nounset|xtrace|verbose|noclobber` | a command that has any of these and a delete is refused |
| The last pipeline stage runs in the current shell | a `cd` there makes the folder unknown afterwards |
| `echo` reads backslash escapes | the guard's `echo` refuses arguments with `\` |

zsh-only syntax the bash grammar cannot parse is refused as unparseable.
`( (…) )` and `((…) )`, which the parser reads as arithmetic, are read the
way bash reads them: arithmetic only when the source text starts with `((`,
ends with `))` and is an arithmetic expression; otherwise nested subshells
(H1).

## Tokens

- **Manifest**: one line per item (`file <path>`, `dir <path>`, `link
  <path>`, `absent <path>`, `truncate <path> (…)`, `discard <path>`, `branch
  <name> at <sha>`, `row <db> <table> rowid=<n>`, …), sorted, duplicates
  removed. **Manifest hash**: SHA-256 of the lines.
- **Token**: 16 hex digits from `/dev/urandom`. It cannot be computed from
  the command. The guard stores each token it issues with a binding: SHA-256
  over the hook input's `session_id`, the working folder, the command
  without the token comment, and the manifest hash.
- **Store**: `tokens.json` in `$NUCLEUS_DELETE_GUARD_STATE`, else
  `$XDG_STATE_HOME/nucleus/delete-guard`, else
  `~/.local/state/nucleus/delete-guard` (mode 700 folder, 600 files),
  changed under an exclusive `flock` and replaced through a rename. The
  guard refuses to use a state folder that is a symlink, is not owned by the
  user that runs it, or does not have mode 700. Every file in it is opened
  with `O_NOFOLLOW`; the new store is written to a file with a random name
  created with `O_EXCL` and then renamed over `tokens.json` (R2-M1), so the
  guard never writes through a symlink. A store entry whose `issued_at` is
  in the future is dropped (R2-M2).
- **Second attempt**: the session sends the command again with
  `# delete-guard: <token>` at its end (same line or its own line). The guard
  lists again, computes the binding, and passes only if the store holds that
  token with that binding, issued less than 10 minutes ago. The token is
  removed when it passes, so it works once. A token from another session,
  folder, command or list, a used token, an expired token and a token the
  guard never issued are refused with the current list and a new token.
- The comment counts only when the command parses to the same syntax tree
  with and without it, so the same text inside a string or a heredoc is not a
  token.
- **Globs** (M3, partial): a command that is one `rm`, `unlink` or `rmdir`
  with globs gets no token of its own. The refusal gives the same command
  with each matched path written out, and the token is bound to that form, so
  a file that matches the glob later is not deleted unlisted.
- A session id is required for a token; without one the delete is refused.
- The store stops a session from passing a token the guard did not issue.
  The binding formula is public and the session id is the name of the
  session's transcript file, so a session that can write the store can
  forge an entry. The guard refuses commands that name the store (see
  "Commands the guard refuses", item 12). It does not stop a program that
  writes the store without naming it in the command (a script, inline code
  that builds the path); the write sandbox (layer 2) is the layer that keeps
  programs out of that folder.
- **Action hash** (the ADR-040 request record): SHA-256 over the tool name,
  the working folder, the session id and the command.

## Delete forms and their dry runs

| Form | Dry run |
|---|---|
| `rm` (`-r`, `-d`, `--`, options after operands) | The guard's glob expansion (`*`, `?`, `[…]` with `!` or `^`, POSIX classes, zsh `**`; hidden names need a literal dot; a glob without a match stays literal), then every entry of each tree without following symlinks, by real path. An operand ending in `/` that is a link to a folder lists the target tree. `.` and `..` as the last component are not listed (rm refuses them). |
| `rmdir`, `rmdir -p` | Empty folders, and each written parent that becomes empty. |
| `unlink` | The file (a link itself). |
| `find … -delete`, `-exec`/`-execdir rm|rmdir|unlink … ;`/`+` | The guard's `find`: primaries `-name -iname -path -ipath -wholename -type -empty -newer -mtime -atime -ctime -mmin -amin -cmin -size -links -inum -uid -gid -prune -print -print0 -ls -printf -depth -maxdepth -mindepth -xdev`, operators `! -not -a -o ( )`, options `-H -P` (BSD `-x -d -f -E -s`). BSD rounding of times on macOS's `find`, GNU rounding for `gfind`. `-delete` removes a folder only when everything in it went. Fixed operands of a delete `-exec` are listed (H13): against find's folder for `-exec`, against each found file's folder for `-execdir`. Any other primary, `-L`, `-ok`, `{}` inside a word, or another `-exec` next to the delete: the operator. |
| `… \| xargs rm|rmdir|unlink`, `xargs rm < file`, `xargs -a` | The input is computed by the guard: `echo`, `printf` (`%s`, `%%`, `\n`, `\t`, `\\`, `\0`), `cat`, `find` (printing only), `ls` (`-1 -a -A`, one operand), `sort` (`-u -r`), `uniq` (no options, one operand), `grep` (`-E -F -G -v -i -x -l -L -r -R -s -q -h -H -I -e`, `--include/--exclude/--exclude-dir`, patterns the regex crate reads the same way), `head`/`tail` (`-n N`, only after ordered input), `git ls-files` (read-only options). Anything else is refused. Split the way xargs splits (`-0`, `-d`, `-I`, `-E`, quotes). Empty input lists the fixed operands unless `-r` (M4). `xargs` that passes names to another deleting command is refused. |
| `git clean` | Read-only git: `git clean --dry-run` with the user's clean options unchanged (`-ff` kept, so nested repositories are listed); folders with their contents. A path git would remove that the guard does not find goes to the operator. A command that is already `-n` passes; `-e` values in a cluster are read like git reads them. |
| `git reset --hard [<commit>]` | Index against the target (`diff-index --cached`), working-tree changes found by the guard hashing each tracked file itself (no clean filter runs; a filtered file counts as changed, never as unchanged), untracked files the target tree overwrites, and commits that leave the branch (`rev-list`). |
| `git checkout -f [<branch>]`, `git switch -f|--discard-changes`, `git checkout [<tree>] -- <paths>`, `git checkout <paths>`, `git restore <paths>` | Local changes lost in those files (`discard <path>`), staged ones too when the index is reset; untracked files a branch switch overwrites. |
| `git branch -D`, `-d -f`, `-f <name> [<start>]`, `-M`/`-C <old> <new>`, `git checkout -B`, `git switch -C`, `git tag -d`, `git tag -f`, `git update-ref [-d]` | Each ref with its commit; a moved ref lists the commits that leave it. |
| `git reset --soft|--mixed|--keep|--merge <commit>`, `git reset <commit>` (R2-M3) | Like `git branch -f`: `HEAD at <sha> moves to <sha>` and each commit that leaves it. A first operand that is not a commit is a path (unstaging) and passes. |
| `git reflog expire|delete`, `git gc --prune=<any date other than 2.weeks.ago>`, `git gc --prune`, `git prune`, `git update-ref --stdin` | The operator (not listed). |
| `git filter-branch`, `git filter-repo`, `git read-tree -u` with `-m` or `--reset`, `git checkout-index -f`, `git submodule deinit -f`, `git merge|rebase|am|cherry-pick|revert --abort` (R2-M3) | The operator (not listed). |
| `git worktree remove` | The worktree folder, as `rm -r`. |
| git aliases (`git <alias>`) | Looked up with read-only `git config --get alias.<name>`; a `!` alias is walked as shell code at the top of the work tree, other aliases as git arguments. |
| `git push --force`, `-f`, `--force-with-lease`, `+ref`, `--delete`, `:ref`, `--mirror`, `--prune` | The target is a remote repository: always the operator. |
| `docker rm`, `container rm`, `rmi`, `image rm`, `volume rm`, `network rm` | Docker Engine API `GET …/json` per name. Volumes (also the anonymous volumes of `rm -v`) are outside every folder: always the operator. |
| `docker container|image|network|volume prune`, `system prune` | The API's list endpoints with the prune's filters (label filters only; volumes: anonymous only on API 1.42 and later unless `-a`). `image prune -a` (also inside a cluster such as `-af`, R2-M5), `builder prune` and build cache: the operator. |
| `podman system reset`, `podman machine rm|remove|reset` (R2-M5) | The operator (not listed). |
| `docker exec|run`, `docker compose exec|run`, `kubectl exec … --`, `ssh <host> <command>` | The command is walked; if it deletes anything, the operator (files in a container or on another machine). |
| `docker compose down -v|--rmi`, `docker compose rm`, `kubectl delete|drain`, `dropdb`, `dropuser` | The operator. |
| `rsync --delete*`, both ends local | The guard compares the source and destination trees itself, for the options listed in `walk.rs` (`-a -r -l -v -z -P …`, the `--delete-*` timings); dest entries missing from the source and type changes are listed. Filters (`--exclude`, `--filter`, `-C`, …), `--remove-source-files`, other options, and no `-r`/`-a`: the operator. A remote end: the operator. |
| `truncate`, `tee` without `-a` | Each existing file with content (followed through a link). |
| `>`, `>|`, `&>`, `n>`, `>&file`, `<>` onto an existing file | The file, when it is a regular file with content. `>>`, `/dev/*` and new or empty files pass. |
| `script <file> <command>` | The transcript file, as `>` (unless `-a`). |
| `sqlite3` with `DELETE`, `DROP`, `TRUNCATE`, `UPDATE`, `REPLACE`, `MERGE` (argument, `-cmd`, `-init`, heredoc, here-string, `< file`, a computed pipe) | The database opened read-only by the guard's SQLite library (`query_only`, a progress handler that stops at the time limit): the rowid of every row a simple `DELETE … WHERE …` deletes or an `UPDATE … WHERE …` overwrites; `DROP TABLE` with its row count; `DROP INDEX|VIEW|TRIGGER`. Tables with triggers or foreign-key actions, `ORDER BY`/`LIMIT`/`FROM`/`WITH`, `INSERT OR REPLACE`, `REPLACE`, `INSERT … ON CONFLICT … DO UPDATE` and other forms: the operator. A deleting statement that uses `random()`, `randomblob()`, `changes()`, `total_changes()`, `last_insert_rowid()`, `CURRENT_TIMESTAMP|DATE|TIME` or the string `'now'` deletes other rows on each run: the operator (R2-M4). |
| `sqlite3` with a plain `INSERT` (R2-M4) | The guard reads the schema read-only: an `INSERT` into a table that has a trigger or a `REPLACE` conflict clause in its definition can delete rows (a `REPLACE` conflict also fires foreign-key actions): the operator. Otherwise it passes. |
| `psql`, `mysql`, `mariadb` with those keywords, or `DO`/`EXECUTE`/`CALL`/`COPY` | Not connected: always the operator. |
| `mongosh --eval` with a delete or update call, `redis-cli` with `FLUSHALL`, `DEL`, `UNLINK`, `SET` and the other key-changing commands | Always the operator. |

The walk covers `&&`, `||`, `;`, `&`, pipelines, subshells, brace groups,
`if`/`while`/`until`/`for`/`case` (loop bodies walked twice), functions at
their call (H12), `$(…)` and backticks at any quoting depth, process
substitutions, expanding heredocs, `trap` code, sourced files (`source`,
`.`), and the code of `sh|bash|zsh|dash|ksh -c '…'`, `eval '…'`, shell
heredocs, `/dev/stdin` and shell input from a pipe the guard can compute
(H8).

Wrappers resolved: `sudo`, `doas`, `env` (`-i -0 -v -u -P --unset`; other
options refused), `command`, `builtin`, `exec`, `nohup`, `time`, `nice`,
`timeout`, `stdbuf`, `noglob`, `nocorrect`, `-`, `arch`, `caffeinate`,
`script`, `xcrun`, `setsid`, `flock`, `ionice`, `unbuffer`, `watch`, `su -c`,
`runuser`, `busybox X`, `toybox X`, `repeat`, `taskpolicy`, `sandbox-exec`,
`chrt`, `taskset`, `numactl`, `prlimit`, and Homebrew's `g` prefix of every
coreutils and findutils name the guard knows (`grm`, `genv`, `gtimeout`,
…). `parallel` with a deleting template and `chroot`/`nsenter`/`unshare`
with a deleting command are refused (H7).

## Overwrites and their dry runs

ADR-041 §1.2 counts overwrites as deletes (operator decision, 2026-11-11).
They are detected by the walker, listed by the guard's own reads (`src/overwrite.rs`;
nothing is run), and gated by the same token flow, limits and operator
cases as deletes. A destination that does not exist is not an overwrite:
the command passes (it is still a writer for rule 10 of the refusals).
Lines have the form `overwrite <kind> <path> (<program>)`.

| Form | Dry run |
|---|---|
| `mv SRC… DEST` (GNU and BSD options; `-f`, `-T`, `-t DIR`, `--target-directory=DIR`, `-b`, `-S`, `-u`, `-v`) | The final destination of each source is worked out as `mv` does: `-t DIR` and a last operand that is a folder (followed through a link) give `DIR/<basename>`, `-T` or two operands give the last operand. An existing entry there is listed; the entry is replaced, so a symlink there is listed as the link, and a folder with its contents (rename(2) refuses a non-empty folder, so the list can be longer than what is lost, never shorter). A missing source, `-n`, `--no-clobber`, `--update=none` and `--exchange` overwrite nothing. |
| `cp SRC… DEST` (`-a -r -R -f -p -P -L -H -l -s -T -t --parents --remove-destination …`) | Same destination rules; `--parents` appends the written source path. A regular-file source is written through a destination symlink (the real file is listed and checked, with the written path), except with `--remove-destination`, `-l` and `-s`, which replace the entry. `cp -r` of a folder into an existing folder lists every non-folder entry of the source tree whose counterpart exists at the destination (folders merge). `cp` without `-r` skips a folder source. `-n` and `--update=none` overwrite nothing. |
| `install SRC… DEST` (GNU and BSD options, `-t`, `-T`, `-D`, `-m/-o/-g` values) | As `mv`: the destination entry is replaced. `install -d` overwrites nothing. |
| `dd of=FILE` | An existing regular file (followed through a link), also with `conv=notrunc` (bytes are overwritten). `conv=notrunc` with `oflag=append` only appends and passes. `of=` a block device: the operator. Character devices (`/dev/null`) and a new file pass. A non-literal operand is refused. |
| `sed -i`, `sed --in-place[=SUF]` (GNU rules for `gsed` and on Linux: `-iSUF` attached, `-in` is `-i` with suffix `n`), `sed -i EXT` / `-I EXT` (BSD rules on macOS: the extension is the next word) | Each edited file: the operands after the script (all operands with `-e`/`-f`/`--expression`/`--file`). sed replaces a symlink with the edited copy, so a link is listed as the link; with `--follow-symlinks` the file it points to. A missing file is not listed (sed fails on it). An unknown sed option next to `-i` is refused. |
| `perl -i[EXT]`, `ruby -i[EXT]` (clusters such as `-pi`, `-i.bak`, `-0777 -i`) | The operands after the options (after the script when there is no `-e`). The inline code is still checked for delete calls. |
| `gawk -i inplace`, `awk -i inplace`, `--include=inplace` | The operands after the program (all with `-f`/`-e`/`--source`), without `name=value` assignments. |
| `sponge FILE` (moreutils) | An existing regular file, through a link; `-a` appends. Like `tee`, it is a writer only when it creates a file, so `sort f \| sponge f` is a listed overwrite. |
| `git rm [-r] [-f] PATHSPEC…` | Read-only `git ls-files --cached -- PATHSPEC…` in the command's folder: `git rm <kind> <path>` per tracked file (a superset when `-r` is missing and a pathspec names a folder: git then refuses the whole command). `--cached`: `untrack <path> (git rm --cached: index only, the file stays)`, checked against the allowed folders as the repository's item. `-n`/`--dry-run` passes; `--pathspec-from-file`: the operator. `git -c … rm` is refused like the other deleting subcommands. |
| `git stash drop [stash@{n}|n]`, `git stash clear` | The stash reflog file (`git rev-parse --git-path logs/refs/stash`, read by the guard): `stash stash@{n} at <sha>: <message>` per dropped entry. No stash: nothing is lost (git fails). Any other stash name: the operator. |

`TRUNCATE`, `UPDATE` and `REPLACE` are not in the ADR's list; they are
included because they delete or overwrite rows.

Files the guard reads in place of the command (`< file`, `xargs -a`,
`source`/`.`, `sqlite3 -init`, `psql -f`, the files of its own `cat`,
`grep`, `ls` and `find -newer`) and the folder of `git -C` are resolved the
way open(2) and chdir(2) resolve them: through symlinks, with `..` taken
from the real folder (R2-H6). `git clean` and `git reset --hard` after
`git -C link/..` therefore list the repository git actually changes.

## Commands the guard refuses

The coordinator's reading of §1.6 stays: inline code is refused only when it
contains a delete, overwrite or process-start call; script files and build
tools pass. Refused, with a request to rewrite the command:

1. A delete form whose operands, or a redirection target, contain a
   variable, a command substitution, arithmetic, brace expansion, an
   extended glob, `$'…'` quoting or a zsh `=cmd`.
2. A command name that is an expansion, contains a glob (`/bin/r?`, H5) or
   is a process substitution.
3. `eval`, `sh -c`, `source`, `trap` whose code is not literal; shell code
   from a process substitution, `/dev/fd/*`, or a pipe the guard cannot
   compute (H8).
4. Inline code (`python`, `node`, `bun`, `deno eval`, `perl`, `ruby`,
   `php -r`, `lua -e`, `Rscript -e`, `awk`, `osascript -e`, `pwsh -c`) whose
   names include a delete, overwrite or process-start call. Options are read
   with each interpreter's rules, clusters included (`python3 -Ic`, `perl
   -lne`, `node -pe`, `--eval=`; H9); arguments the guard cannot parse are
   refused. Python's `import … as` and `from … import` are followed;
   `__import__`, `getattr`, `importlib`, `eval`, `exec`, a star import from
   `os`/`shutil`/`subprocess`/`pathlib` and `open(…, 'w')` are refused (M6).
   awk: `system(`, `| getline`, and `print`/`printf` to a file or command.
5. sqlite3: every dot-command other than the read-only ones written in full
   (`.tables .schema .headers .mode .width .indexes .timer .echo .show .help
   .databases .dbinfo .changes .bail .eqp .print .prompt .stats .quit .exit
   .fullschema .lint .explain .timeout .dump` and a few more), abbreviations
   included, under `-readonly` too; `ATTACH`/`DETACH`; `file:` URI names;
   non-literal `-cmd`, `-init` and option values; unknown options (H10).
6. psql: non-literal `-c`/`-f`, and the meta-commands `\i \ir \include \!
   \o \w \g <file> \copy \gexec \lo_* \setenv \cd`. mysql: non-literal `-e`,
   `source`, `\.`, `system`, `\!` (M5).
7. git options that change the repository or settings next to a deleting
   subcommand: `-c` (any; `-c alias.*` always), `--git-dir`, `--work-tree`,
   `--namespace`, `--exec-path`, `--super-prefix`, `--bare`,
   `--config-env`, a `GIT_*` assignment before the command or exported
   earlier in the same command, and `GIT_DIR` and friends in the session's
   own environment (H11). The session's `GIT_CONFIG_COUNT` entries are passed
   on to the dry run, with the guard's settings after them.
8. `alias` definitions in the command.
9. A `cd` the guard cannot follow before a delete: a `cd` inside a
   conditional, a loop, a `case`, a `||` branch or a later `&&` step, a `cd`
   to a folder that does not exist, `popd`, a non-literal folder (H12). A
   `cd` in the background or a subshell changes nothing; a function's `cd`
   stays.
10. **Earlier steps that can change what a later delete removes** (M2). The
    guard sorts each step: deletes it lists, read-only commands (a fixed
    list: `ls`, `cat`, `grep`, `git status|log|diff|show|…`, `mkdir`,
    `touch`, …), and writers (every other program, script, build tool,
    `mv`, `cp`, `ln`, `tar`, `git checkout|pull|…`, a redirection that
    creates a file, `sort -o`, `sed -i`, …). A delete after a writer in the
    same command is refused with a request to run it as its own command.
    Loop bodies are walked twice, so a writer late in a body counts for a
    delete in the next round; a writer in the same pipeline as a delete, or
    after a delete started with `&`, is refused too. A writer after the
    delete is fine (`rm -rf node_modules && npm install`).
11. `find -fprint` and similar next to a delete, `find -ok`, `git clean -i`.
12. **The guard's own files** (R2-M2): any command whose words, or the
    path after `=` in a word (`of=…`, `--file=…`), or an output
    redirection target resolve (as written, through symlinks, and with the
    last component followed) into the state folder, the hook folder
    (`~/.local/share/nucleus/hooks`, and the folder of the running binary
    when it is the installed `delete-guard`), the configuration file, or a
    Claude Code settings file (`…/.claude/settings*.json`, the user's and
    every project's). A glob is checked by its folder. A folder operand plus
    a file name that together name one of those files (`cp settings.json
    ~/.claude/`) counts too. Programs on the read-only list, and git
    read-only subcommands, `diff`, `add` and `commit`, may name them. The
    program's own name is not checked (running the installed hook changes
    nothing).
13. `hash -p` and `hash name=path` (part of R2-H4): they map a command name
    to another program.
14. GNU `xargs -d` / `--delimiter` with a value that is not one ASCII
    character or an escape GNU xargs decodes (`\a \b \f \n \r \t \v \\`,
    `\NNN` octal, `\xHH` hex; R2-M6). Decoded values are split on the
    decoded character.
15. **Process-bound paths** (Linux, found in the third revision): an
    operand, a redirection target, a file the guard reads in place of the
    command (`< file`, `xargs -a`, `source`, …), a `cd` folder or a `git -C`
    folder that reaches `/proc` (`/proc/self`, `/proc/thread-self`,
    `/proc/<pid>/cwd|root|fd`) or `/dev/fd`, `/dev/stdin|stdout|stderr`, as
    written or through any symlink on the way (links are read, not
    followed, chains included; more than 40 links count as reaching one).
    Resolved in the guard's own process these name the guard's working
    folder and descriptors, so `rm /proc/self/cwd/victim` was listed as a
    file in the guard's folder while the shell deletes the one in its own.
    A `cd` there makes the folder unknown. Output redirections to `/dev/*`
    (`> /dev/null`, `> /dev/stderr`) still pass: they write no file.

Also refused: a command the bash grammar cannot parse, `xargs` whose names
come from the caller's input. Every refusal asks for a plain form and
recommends moving files to the Trash.

## When a delete goes to the operator

Every case below goes to `approval::operator_approval`, the one integration
point for ADR-040. It receives the shared request record (session, working
folder, command, manifest, reasons) and runs `<program> approvals request
--kind delete` in the Nucleus workspace, both named in the `[approvals]`
table of the configuration (the installer writes it: the installed
`nucleus-approvals` and the `--nucleus-root` folder). The answer decides:

- `granted`: the operator approved exactly this command, folder, session and
  dry-run list (the store computes the action and manifest hashes); the
  command passes, and the grant is used, once.
- `pending`: the request is recorded and routed (the session's chat, or
  WhatsApp and the dashboard for background work); the guard refuses with
  the reasons, the list and the approval message, which ends with "waiting
  for approval #N". After the approval the session sends the same command
  again, without a token comment.
- `refused`, no `[approvals]` table, or a program that fails, does not
  answer within 10 seconds (or the guard's own limit), or answers anything
  else: refused, the text names each case.

- **More than 20 items.** Every entry counts, the contents of a deleted
  folder included.
- **Outside the allowed folders**, by real path. Allowed: the session's
  working folder, `/tmp`, and the `allowed` folders of the configuration
  (the installer adds the main Nucleus checkout's `memory/`, never a
  worktree's). A git ref or commit counts as being in its repository's
  folder.
- **A protected top-level folder**: the home folder always, and the
  `protected` folders of the configuration.
- **Targets outside every folder**: a destructive push, a remote rsync end,
  a database server, docker volumes, a container, another machine.
- **Parts the dry run cannot list**: see the tables above, a dry run that
  fails, a listing over 100 000 entries, the time limit.
- **No configuration on the machine**: the file is
  `~/.config/nucleus/delete-guard.toml` (or `$NUCLEUS_DELETE_GUARD_CONFIG`).

## Time limits

### What Claude Code does when the hook fails

Source: https://code.claude.com/docs/en/hooks (read 2026-11-11 from
`https://code.claude.com/docs/en/hooks.md`; Claude Code 2.1.322 on this
machine). The documented behaviour, quoted:

- Field table: "`onFailure` … What happens to the action when the hook
  fails: `"continue"`, the default, or `"block"`. … Requires Claude Code
  v2.1.295 or later".
- Section "Block the action when a hook fails": "On most events, when a hook
  fails or times out, Claude Code still carries out the action. … To block
  the action instead, set `"onFailure": "block"` on a `command` or `http`
  hook."
- What counts as a failure: "**Can't start**: a command hook fails to
  start, for example because the script or executable doesn't exist";
  "**Exit code other than 0 or 2**"; "**Timeout**: the hook reaches its
  `timeout`"; "**Invalid output**: the JSON output can't be parsed or fails
  schema validation".
- "With `"block"` set, a failure does what exit code 2 does on that event
  … For example, a `PreToolUse` failure blocks the tool call".
- "On `PreToolUse`, a timed-out `command`, `http`, or `mcp_tool` hook
  doesn't block the tool call, except for hooks whose failure blocks the
  action. … To block the call when a `command` or `http` hook times out,
  set `onFailure: "block"`."
- The field has no effect on `async`/`asyncRewake` command hooks (the guard's
  entry sets neither).

So the documentation confirms that, with `"onFailure": "block"`, a
PreToolUse command hook that times out, cannot start, crashes (exit status
other than 0 or 2) or prints invalid JSON blocks the Bash call, and that
without the field each of these lets the call run. This was read in the
documentation only; it has not been observed in a live Claude Code session
on this machine (see "Verification not done yet").

### The guard's own limits

A command hook's default timeout is 600 seconds. The guard has four layers
so that no timeout leads to a pass, also if `onFailure` were ignored:

1. `guard::decide` has 15 seconds. Every walk, hash loop, git run, docker
   request and SQLite query checks the limit; past it, the part being listed
   becomes "not listed" (the operator), and a decision that would pass after
   the limit refuses instead.
2. The binary runs the decision on a worker thread and refuses after 20
   seconds, then exits, even if the worker is blocked in a system call.
   Input files are opened non-blocking and must be regular files, so a FIFO
   never blocks a read.
3. The wrapper kills the binary after 30 seconds
   (`NUCLEUS_DELETE_GUARD_WRAPPER_LIMIT`) and exits 2.
4. The settings entry has `"timeout": 60` and `"onFailure": "block"`.

## Installation

`tools/hooks/install-delete-guard.sh` (not run against a real settings file
yet):

- copies the wrapper and the `delete-guard` binary (built with `cargo build
  --release -p delete-guard`) to `~/.local/share/nucleus/hooks/` (`--dest`),
  so removing a worktree or a build folder does not remove the hook (H15);
- writes the settings command as `[ -x '<dest>/delete-guard.sh' ] && exec
  '<dest>/delete-guard.sh'; echo '…missing…' >&2; exit 2`, so a missing
  wrapper refuses every Bash command; the wrapper refuses when its binary
  is missing;
- replaces any earlier delete-guard entry (also one that points into a
  checkout) instead of adding a second;
- follows a symlinked settings file and changes the file it points to;
- changes the settings file under a lock, and only if its content did not
  change since it was read; keeps other hooks, keys and the file mode;
- writes the configuration once (mode 600), with the main checkout's
  `memory/` allowed (`--nucleus-root`, else `$NUCLEUS_WORKSPACE_ROOT`, else
  the repository's main work tree).

## Known gaps

- **Time between check and run** (M3, inherent): the list is computed when
  the hook runs; the command runs after the permission flow. Only a single
  `rm`/`unlink`/`rmdir` with globs is rewritten to written-out paths. Files
  created later inside a folder given to `rm -r`, or matched by a glob in a
  longer command, are deleted unlisted.
- Aliases and functions from the user's shell startup files (Claude Code's
  shell snapshot) are not resolved; an `rm` alias there is not seen.
- The hook process's environment is Claude Code's; variables exported by the
  shell snapshot (for example `GIT_DIR`) are not seen by the guard.
- Overwrites are gated like deletes, so an overwrite outside the allowed
  folders goes to the operator: `cp target/release/x ~/.local/bin/x` onto an
  existing file waits for an approval, as `rm ~/.local/bin/x` does. An overwrite after a writer in the same
  command is refused (rule 10): `cargo build && cp a b` with an existing
  `b` must run as two commands. A destination an earlier step of the same
  command creates is overwritten unlisted (the check sees it missing).
- `mv` onto an existing non-empty folder lists the folder's contents, though
  rename(2) refuses it; `git rm` without `-r` lists a folder pathspec's
  files, though git refuses it. Both lists are longer than what is lost.
- Forms not detected (each is a writer, so a later delete in the same
  command is refused, but the form itself passes): `shred`, `podman` beyond the
  docker forms and `system reset`/`machine rm`, `find -fprint` truncating
  its file (refused next to a delete, otherwise a writer), SQL functions
  that delete when called from a `SELECT` on a server, in-place edits by
  other programs (formatters with `--write`/`-w`, `ex`/`vim` scripts,
  `git apply`, `patch`), `git stash pop` (drops the entry after applying),
  and (R2-M7):
  `ln -sf <src> <file>` and `ln -f <src> <file>` (an existing regular file
  is replaced), `tar xf <archive>` and
  `unzip -o <archive>` over existing files, `sed -n 'w <file>'` (BSD sed
  opens `w` files for writing at start, so the file is emptied), `sed
  's/x/rm victim/e'` (GNU sed runs the result as a command), `ex -sc '!rm
  victim' -cx <file>`, `vim -es -c '!rm victim' -c q`, `expect -c 'spawn
  rm victim'`, `tclsh <<< 'file delete victim'`, `node --import
  'data:text/javascript,…rmSync…'`, `python3 -c "f=open; f('victim','w')"`.
- The inline-code check is a list of names, not a parser of each language.
  Script files and build tools are not covered until the sandbox.
- The guard's `find`, `grep` and rsync read the subsets listed above;
  anything else goes to the operator or is refused. `-mmin`-style
  boundaries follow the flavor's rounding as documented by BSD and GNU find.
- The writer list is strict: a delete after any program the guard does not
  know as read-only must run as its own command.
- Non-UTF-8 file names (Linux only; APFS refuses them) are shown with
  replacement characters in the list lines; the paths used for the checks
  are exact, but `xargs` input is split as text.
- The guard's own files (token store, hook folder, configuration, Claude
  Code settings files) are protected only against commands that name them
  (item 12 of the refusals). A program that writes them without naming them
  in the command (a script, inline code that builds the path, a variable)
  is not stopped; they depend on the write sandbox (layer 2). A command
  that moves or deletes a folder above them (`mv ~/.claude x`) is not
  refused by that rule; `rm` of such a folder is listed like any delete.
- Each docker daemon other than a local Unix socket (TCP, SSH, a context
  with another endpoint) goes to the operator.
- The overwrite option sets of the BSD tools (macOS `sed -i EXT`, `mv
  -h`, `cp -c -X`, BSD `install -B -f -M`) are read from their manual pages;
  the third revision ran on Linux only, so the macOS-only branches have no
  test run yet (see "Verification not done yet").
- ADR-041 open question 1 (whether ADR-003's `Bash(rm:*)` denylist entry
  stays) is not decided by this change.

## Not covered by the hook (layer-2 sandbox territory)

The round-2 review (`/tmp/review-041-r2.md`) found these forms. Under the
threat model of this round, the hook stops deletes caused by a mistaken or
badly formed command and refuses what it cannot read; a session that
constructs a bypass on purpose is the write sandbox's case (layer 2), which
ADR-041 records as the boundary for programs. Each form below passes the
hook today.

- R2-H1: `rg --pre rm -l valuable .` (also `rg --pre=rm`, `fd victim -x rm {}`, `fd -t f victim -X rm`, `git grep -Orm valuable`, `git grep --open-files-in-pager=rm valuable`): programs on the read-only list that run another program.
- R2-H2: `git -c core.fsmonitor='rm victim' status` (also `GIT_EDITOR='rm victim' git commit --allow-empty`, `EDITOR=…`, `GIT_EXTERNAL_DIFF='rm victim' git diff`, `GIT_SSH_COMMAND='rm victim' git fetch`): git settings and variables that run a program, next to a non-deleting subcommand.
- R2-H3: `uv run rm victim` (also `uv run python3 -c "import os; os.remove('victim')"`, `poetry run`, `bundle exec`, `pnpm exec`, `npx -c 'rm victim'`, `npx -y rimraf victim`, `mise exec -- rm victim`, `direnv exec . rm victim`, `ssh-agent rm victim`, `nix-shell --run 'rm victim'`, `sudo -nu root rm victim`): launchers whose arguments are a command.
- R2-H4: `functions[ls]='rm victim'; ls` (also `zmodload zsh/files; zf_rm victim`): command names remapped in the same command. `hash ls=/bin/rm` and `hash -p` are refused (item 13).
- R2-H5: `ls *(e:'rm victim':)` (also `x='$(rm victim)'; echo ${(e)x}`, `typeset -A a; x='a[$(rm victim)]'; (( x ))`, `[[ x -eq 1 ]]`, `let x`, `echo $(( x ))`, `trap -- 'rm victim' EXIT`): zsh and shell constructs that run text as code.
- R2-H7: `sqlite3 t.db -init init.sql 'SELECT 1'` (options after the database name), `sqlite3 :memory: "SELECT edit('x','rm victim')"`, `sqlite3 :memory: "SELECT writefile('victim','')"`, `sqlite3 t.db "SELECT load_extension('./evil')"`.
- R2-H8: `ssh host <<'EOF'` / `rm -rf /srv/x` / `EOF` (also `echo 'rm -rf /srv/x' | ssh host`, `ssh host 'bash -s' <<'EOF' …`, `ssh -o RemoteCommand='rm -rf /srv/x' host`): ssh with the remote code on standard input or in an option.

## Linux

Tested on the homelab (Linux 7.2, glibc, GNU coreutils/findutils/sed,
git at `/usr/bin/git`, bash) on 2026-11-11. What was Linux-specific:

- **Build**: the crate linked the system SQLite (`-lsqlite3`), and Linux
  machines without the development package (`libsqlite3-dev` /
  `sqlite3-devel`) have only `libsqlite3.so.0`, so the build failed at link
  time. `rusqlite` now uses `bundled`; the `nucleus` build already linked
  the bundled copy through sqlx, so the hook binary is self-contained on
  both systems.
- **Installer and its tests**: `stat -f '%Lp'` (BSD) was tried first; GNU
  `stat -f` is file-system status and succeeds with other output, so the
  mode copy failed. GNU `stat -c '%a'` is now tried first (BSD stat has no
  `-c`). The installer's SHA-256 falls back to `sha256sum` where `shasum`
  is missing; the test script compares with `cksum`.
- **/proc and /dev/fd**: see item 15 of the refusals.
- **Trash**: the refusal text recommends `~/.local/share/Trash/files/`
  (freedesktop.org Trash specification) on every system but macOS
  (`~/.Trash/`); a test checks it on Linux.
- **GNU forms**: `find` is GNU on Linux (GNU rounding of times), xargs
  reads GNU options (`-r`, `-d`, `-a`) on every system, and `sed` reads GNU
  options on Linux. No other test needed a Linux change.

## Verification done

- Round 3 (Linux, 2026-11-11): `cargo test -p delete-guard`: 76 tests, all
  passing (the 66 earlier ones unchanged except that `git stash drop|clear`
  is now listed rather than sent to the operator). New: `ow_…` tests for
  every overwrite form above (destinations that exist and do not, `-n`,
  `-t`, `-T`, `--parents`, `cp -r` merges, symlinked destinations written
  through or replaced, `dd` onto a file and `/dev/null`, GNU `sed -i`
  clusters and `--follow-symlinks`, `perl -i`, `ruby -i`, `gawk -i
  inplace`, `sponge`, `git rm` with and without `--cached`, `git stash
  drop|clear` with and without entries, the token flow and an earlier
  writer), each checking that the dry run changed no file and no stash
  entry; `linux_process_bound_paths_are_refused` and
  `linux_trash_hint_is_freedesktop`. `cargo check -p nucleus` passes.
  `tools/tests/test-install-delete-guard.sh`: 13 cases, all passing on
  Linux after the `stat` fix (6 failed before). The built binary was also
  run with `check` against a scratch folder and a temporary HOME for the
  `/proc` forms and common GNU forms (`rm --one-file-system
  --preserve-root=all`, `find -delete`, `find -print0 | xargs -0 -r rm`,
  `xargs -d '\n' -a`, `install -Dm755`, `cp -a`, `mv -vt`, `sed -i -E`).

- Round 2: `cargo test -p delete-guard`: 66 tests. The `r2_…` tests in
  `src/tests.rs` use the round-2 review's demonstrating commands for R2-M1
  (links at the old temporary names, at `tokens.json` and at `lock`; a
  state folder of mode 755 and one that is a symlink), R2-M2 (the guard's
  own files; a future `issued_at`), R2-H6 (`git -C olink/..`, `xargs rm <
  olink/../names`, `xargs -a`, `cat … | xargs rm`, `source olink/../…`),
  R2-M3, R2-M4, R2-M5, R2-M6 and the `hash` part of R2-H4, and they fix the
  two tests the review found did not test what they claimed (the token
  marker as the last text of an `echo` word, and a token computed with the
  public binding formula). Their state folders are under the scratch
  folder, and no test runs a command it decides.
- Round 1: `cargo test -p delete-guard`: 55 tests. A regression test for each High
  and Medium review finding uses the review's demonstrating commands
  (`h1_…` to `h14_…`, `m1_…` to `m6_…` in `src/tests.rs`), plus the earlier
  detection, list, escalation and refusal tests, and unit tests of the glob
  matcher, path resolution, `find`, inline-code reading and the token store.
  The H3 test runs every command that ran programs or wrote files in the
  review and checks that no marker file and no target file was written.
- The review's demonstrating commands run once more through the built
  binary in a scratch folder: every one is refused, and no file was created.
- `tools/tests/test-install-delete-guard.sh`: 13 cases against temporary
  settings files: a new file (copied files, `onFailure`, timeout, a command
  that does not name the checkout), a second run, the wrapper passing input
  and output, the wrapper's own time limit, a missing binary, a missing
  wrapper, existing hooks kept and an old checkout entry replaced, a
  symlinked settings file, invalid JSON, an existing configuration (exit
  status checked), a held lock, `--uninstall`, a relative folder and a
  missing binary.
- A live check of the wrapper with the built binary and PreToolUse JSON in a
  scratch folder: first attempt refused with a token, second attempt passes,
  the same token again is refused, a token from another session is refused.

## Verification not done yet

- The bot-session test (`nucleus-test-*`) before installation, with the
  operator present.
- A real installation (the installer has run only against temporary files).
- A live check that Claude Code 2.1.322 blocks a Bash call when the hook
  entry has `"onFailure": "block"` and the hook fails or times out; only the
  documentation was read (see "What Claude Code does when the hook fails").
- The overwrite forms on macOS: the BSD option branches (`sed -i EXT`,
  `install` on macOS) have not run; the next macOS run of `cargo test -p
  delete-guard` covers the shared code, and the BSD `sed` case in
  `ow_in_place_edits`.
- The ADR-040 escalation in a real Claude Code session (it is tested with
  the real `nucleus delete-guard hook` and `nucleus approvals request`
  binaries in `nucleus/tests/delete_approval_it.rs`, with a temporary home).

## Layer 2 — the write sandbox

Status: built and tested; the sandbox is turned on nowhere. The installer
and the `claude` function have run only against temporary files and a fake
`claude`, no session has run sandboxed, and nothing was installed on any
machine.

### What was built

| Part | Path |
|---|---|
| Write profiles, the two lists, the settings object, `[sandbox]` | `core/src/sandbox/mod.rs` |
| Violation reader and `allowWrite` proposals | `core/src/sandbox/collect.rs` |
| Machine and launcher check | `core/src/sandbox/doctor.rs` |
| Compare-and-replace of a settings file | `core/src/sandbox/replace.rs` |
| `nucleus sandbox settings\|show\|collect\|doctor` (and the hidden `replace-file`) | `core/src/cmd/sandbox.rs` |
| `--settings` at spawn (Rust) | `build_claude_args` in `core/src/claude_session.rs`; `core/src/session_profile.rs`; `WorkerProfile::write_profile` in `core/src/tasks.rs` |
| `--settings` at spawn (WhatsApp) | `messaging/whatsapp/src/sandbox.ts`, `launchWindow` in `messaging/whatsapp/src/claude_session.ts` |
| `--settings` for the operator's sessions | the `claude` function in `tools/claude-wrapper.zsh` |
| Installer for the interactive sessions | `tools/sandbox/install-sandbox-settings.sh` |
| Lock shared by the settings installers | `tools/lib/settings-lock.sh` |
| Script tests (temporary files only) | `tools/tests/test-install-sandbox-settings.sh`, `tools/tests/test-claude-wrapper.sh` |
| Configuration | `[sandbox]` in `nucleus.toml.example` |

### What Claude Code does

Source: code.claude.com/docs/en/sandboxing, /settings and
/settings-reference (read 2026-11-11 from the `.md` pages; Claude Code
2.1.322 on this Mac). Facts the design depends on:

- A sandboxed command can write to the working folder, the per-user temp
  folder, the `--add-dir` folders and `sandbox.filesystem.allowWrite`.
  `sandbox.filesystem.denyWrite` takes precedence over all of these. User
  settings `permissions.additionalDirectories` and `Edit(...)` allow rules
  also open writes, and `sandbox.excludedCommands` runs commands outside the
  sandbox.
- Array settings (`allowWrite`, `denyWrite`) are merged across every
  settings scope a session loads; a Boolean such as `enabled` comes from the
  scope with the highest precedence, and `--settings` is above the user
  settings file. A list in the user settings file therefore reaches every
  session, whatever its `--settings` says.
- `allowUnsandboxedCommands: false` given through `--settings` makes the
  sandbox admin-required: repository settings that loosen it are ignored.
- In the write lists only a trailing `/**` wildcard works on Linux; a
  relative entry in the user settings file resolves under `~/.claude`.
- Claude Code denies its protected paths whatever the lists say: most of
  `~/.claude`, the `.claude` settings files, skills, agents, commands and
  hooks in the working folder and the folders above it, and `.git/hooks`
  and `.git/config` of the working folder.
- The sandbox covers Bash, PowerShell and Monitor commands and their child
  processes. Read, Edit and Write follow permission rules; hooks, MCP
  servers and status line commands run outside the sandbox (the ADR-040 and
  ADR-041 hooks therefore keep writing their own files).
- Turning the sandbox on also confines the network: no direct route out,
  allowed domains start empty; in auto mode a command names the hosts it
  needs and the classifier reviews them; `dontAsk` refuses.
- Violations. On macOS Claude Code reads the Seatbelt denials from the
  system log (`log stream`, the text after `Sandbox:`) and appends them to
  the Bash tool result:

  ```text
  <sandbox_violations>
  touch(4242) deny(1) file-write-create /Users/u/sandbox-probe
  </sandbox_violations>
  ```

  Network denials of the sandbox proxy read `deny network-outbound
  host:port (reason)`. This format was read from the 2.1.322 binary (the
  function that appends the block and its log predicate), not from the
  documentation. On Linux bubblewrap reports nothing: a denied write is
  only the command's own `Read-only file system` error.

### Write profiles and lists

`nucleus_core::sandbox::WriteProfile` names what a session writes. Each
session constructor picks one:

| Write profile | Sessions | `allowWrite` | Extra `denyWrite` |
|---|---|---|---|
| `interactive` | the operator's sessions (`claude` function) | Nucleus `memory/`, `.nucleus/`, the vault, Tier-2 memory, the build folders, the `npm_prefix` folders, `extra_write.interactive` | — |
| `agentic` | `one_shot_agentic`, `one_shot_mcp`, `interactive_pool` (Discord, dashboard chat), the WhatsApp sessions, `WorkerProfile::Agentic` | Nucleus `memory/`, `.nucleus/agents` and `.nucleus/.git`, the vault, Tier-2 memory, `extra_write.agentic` | every entry of the workspace root except `memory/`, `.nucleus/` and `agentic_workspace_write`; the names tools load (`AGENTIC_DENIED_ROOT_NAMES`) whether or not they exist; the other entries of a folder on the way to an `allowWrite` path; every entry of `.nucleus/` except `agents` and `.git`, and `.nucleus/.claude` |
| `utility` | `one_shot_utility` | `extra_write.utility` only | the Nucleus state trees |
| `code` | `WorkerProfile::Code` (the issue pipeline's implementation worker, working folder = its clone) | the build folders, `extra_write.code` | the Nucleus state trees |
| `no-bash` | `one_shot_no_tools`, `WorkerProfile::ReadOnly` | nothing (these sessions have no Bash) | the Nucleus state trees |

The Nucleus state trees are the workspace root, `.nucleus/`, the vault and
Tier-2 memory (`Sandbox::forbidden_trees`). Claude Code makes the working
folder and every `--add-dir` folder writable whatever `allowWrite` says;
utility sessions start in the workspace, and the distiller's utility session
adds the whole vault to search it, so an empty `allowWrite` alone did not
stop them writing vault notes, `.nucleus/` or `memory/` databases (review
R2). A `denyWrite` entry takes precedence. The `code` worker's clone is under
`[work] clones_dir` (`~/nucleus-work` by default), outside these trees; a
`clones_dir` inside one of them makes the worker's own writes fail, which is
visible, not a widening. The `agentic` profile cannot deny the working folder (the workspace): its
sessions write `memory/`, which is inside it, and a deny of the workspace
would also deny `memory/`. It denies the other entries of the workspace
root instead (see "Agentic working-folder writes").

The build folders are `toolchain_write` (`~/.cargo`, `~/.rustup`, `~/.npm`
and sccache's cache: `~/Library/Caches/Mozilla.sccache` on macOS,
`~/.cache/sccache` on Linux) and the folders named by `CARGO_HOME`,
`RUSTUP_HOME`, `CARGO_TARGET_DIR`, `SCCACHE_DIR` and `npm_config_cache` /
`NPM_CONFIG_CACHE` in the environment of the process that renders the
settings (`Paths::tool_dirs`, review R5). An environment value that is
relative or covers the home folder is refused with the variable's name.
For the interactive profile the environment is the installer's shell; for
the bots it is the service's launchd environment.

`npm_prefix` (review R6) is the npm global prefix for the interactive
profile; its `lib/node_modules`, `bin` and `share/man` become writable. It
must be a folder below the home folder (`npm config set prefix
~/.npm-global`). A system prefix (`/usr/local`, `/opt/homebrew`) is refused:
writing its `bin` would let a sandboxed command replace programs that run
unsandboxed later. With `npm_prefix` empty a global install is not part of
the sandboxed workflow (it fails sandboxed and, in the trial, is retried
after the permission prompt). The old key `npm_global` is gone.

`denyWrite` for every profile holds each file whose change would undo a
protection or make the operator's own unsandboxed programs run code later:

- `~/.claude/settings.json`, `~/.claude/settings.local.json` and the
  workspace's `.claude/settings.json` and `.claude/settings.local.json`
  (the hooks of ADR-040 and ADR-041);
- `~/.config/nucleus` (ADR-040's key, seal and approved copies, the delete
  guard's configuration, and the interactive sandbox settings file), the
  delete guard's token store (resolved as the guard resolves it:
  `NUCLEUS_DELETE_GUARD_STATE`, `$XDG_STATE_HOME`, else
  `~/.local/state/nucleus/delete-guard`) and `~/.local/share/nucleus/hooks`;
- `memory/approvals.db` with its `-wal`, `-shm` and `-journal` files, and
  `memory/authorization-epoch.json`;
- `nucleus.toml` and `.env` of the workspace;
- `~/.config/commit-guard`, `~/.config/git` and `~/.gitconfig`;
- `.git/hooks` and `.git/config` of the workspace, of `.nucleus/` and of the
  vault, when each is a git repository;
- ADR-040's own protected list for the effective `[approvals]` settings
  (`approvals::seal::Protected::for_workspace`, seal overlay applied): the
  TOTP secret wherever `approvals.dashboard.totp_secret_file` points, its
  `.used`, `.locked` and `.state` sidecars and its `.tmp` file, with their
  canonical forms (review R4). The `.state` sidecar and the `.tmp` file were
  missing from ADR-040's list too; `totp::SIDECARS` and `totp::temp_path`
  now name them for both;
- `extra_deny`.

Configured entries are checked when the table is read: an absolute or `~/`
path, no `..`, no wildcard except a trailing `/**`, and an `allowWrite`
entry may not be `/`, the home folder or a folder above it. Values that
would turn the sandbox off or let a command leave it are refused, not
obeyed (review R3): `fail_if_unavailable = false` and
`allow_unsandboxed_commands = true`. The keys stay so that a configuration
that names them with the safe value is still read. Every bot profile's
settings are therefore always `enabled`, `failIfUnavailable: true`,
`allowUnsandboxedCommands: false` and the two lists, nothing else. `nucleus
sandbox show` prints every list.

### Launchers: who passes which settings

No write list is in the user settings file (review R1). Each launcher
passes its own `sandbox` object through `--settings`; the user settings file
keeps the global hooks and the operator's other keys, so the hooks stay live
in every session without a copy taken at spawn time.

| Launcher | Settings | How |
|---|---|---|
| Rust services (reminders, Discord, dashboard chat, distiller, tasks, work pipeline) | the profile's object, or `{"sandbox":{"enabled":false}}` while the switch is off | `build_claude_args`, fresh and `--resume` alike; launched through `env … claude`, not through the zsh function |
| WhatsApp bot | the same, from `nucleus sandbox settings --profile <p>` | `launchWindow` in `claude_session.ts`; also `env … claude` |
| The operator's terminal (zsh) | `~/.config/nucleus/sandbox/interactive.json` | the `claude` function of `tools/claude-wrapper.zsh`, sourced from `~/.zshenv` |
| Orca terminals (typed or dispatched Claude agents) | same as the terminal | Orca runs `zsh -l` and types `claude`; this session's own process shows `claude --add-dir=<main>/.nucleus …`, the form only the function adds |
| tmux windows started by hand | same as the terminal | zsh |
| `claude-cli://` deep links, the desktop app, IDE extensions | none: no sandbox | not covered |
| bash or sh, `command claude`, an absolute path to the binary | none: no sandbox | not covered |
| Orca Codex agents | not Claude Code | out of scope |

The `claude` function (ADR-032's wrapper, extended):

- With the interactive file present, every start gets `--settings=<its
  JSON>`, in every folder (not only Nucleus checkouts).
- A caller's own `--settings` (`--settings VALUE` or `--settings=VALUE`, JSON
  or a file) with a `sandbox` key is the caller's choice (a Nucleus launcher
  that goes through zsh, or the operator on purpose): the arguments pass
  unchanged and no `--add-dir` is added. This closes the review's note that
  the function added the main checkout's `.nucleus` to a launch from a
  linked worktree that carried narrow settings.
- A caller's `--settings` without a `sandbox` key is composed into one object
  (the caller's keys plus the interactive `sandbox`); the flag is never
  repeated.
- An invalid or incomplete interactive file, more than one `--settings`,
  unreadable caller settings or a missing `jq` refuse the start. `command
  claude …` starts a session without the function.
- An `--add-dir` that already names `.nucleus` no longer skips the settings
  (the old function returned early there).

Sessions the function does not reach run without the interactive sandbox.
`nucleus sandbox doctor` reports this ("not covered", a warning) whenever the
interactive file is installed, and reports a missing `~/.zshenv` line as a
failure. Those sessions get the user-level fallback (open question 6,
decided: see "User-level fallback" below).

The doctor also checks, without changing anything:

- the user settings files (`~/.claude/settings.json`,
  `settings.local.json`): `sandbox.filesystem.allowWrite` or `denyWrite`
  fails the doctor (they reach every session); `permissions.additionalDirectories`,
  `Edit(...)`/`Write(...)` allow rules, `sandbox.excludedCommands` and
  `sandbox.filesystem.disabled` are warnings; `sandbox.enabled` is shown;
- the interactive file: missing (information), equal to what `[sandbox]`
  renders now (ok), different (warning: run the installer again), not JSON
  (failure: the function refuses to start sessions).

### Session spawning

- `SpawnOptions::sandbox` and `PoolConfig::sandbox` hold the shared
  `Sandbox` (from `Settings`, through `ClaudeConfig::sandbox`, so every
  `ProfileContext` already carries it) and the write profile.
  `build_claude_args` passes `--settings <compact JSON>` in the argument
  list, for the no-tools session too. No file is used for the bots: a
  settings file under `memory/` would be writable by the session itself.
- With `[sandbox] enabled = false` (the default) every Nucleus session gets
  `{"sandbox":{"enabled":false}}`.
- `Settings::load`: with the switch on, an invalid `[sandbox]` (a bad entry,
  a refused value, a bad build folder variable) or a missing `HOME` fails the
  load; with it off, the error is logged and the sessions stay off.
- The WhatsApp sessions (TypeScript) no longer read the switch themselves.
  The handwritten TOML reader missed `["sandbox"]`, `"enabled" = true` and
  `sandbox.enabled = true` and returned off (review R3). Each spawn runs
  `nucleus sandbox settings --profile <p>`, which reads `nucleus.toml` with
  the `toml` crate (`Sandbox::load_for_spawn`, the rule of `Settings::load`:
  a file that is not valid TOML or a `[sandbox]` of the wrong type is an
  error, an invalid entry with the switch off gives off). The output must be
  exactly the off object or a complete bot object (`isCompleteBotSandbox`:
  the four keys, `failIfUnavailable: true`, `allowUnsandboxedCommands:
  false`, string lists, a non-empty `denyWrite`, no other key); anything
  else, a failure or no JSON refuses the spawn. Without a built binary the
  spawn gets off only when `nucleus.toml` does not exist or cannot name the
  sandbox (no `sandbox` text in any letter case and no `\u` escape);
  otherwise it is refused.
- `nucleus sandbox` is in the restore gate's exempt list
  (`restore_gate::EXEMPT`): it reads `nucleus.toml` and files, no database,
  so a WhatsApp spawn during a rollback is not refused by it.
- `SpawnOptions` written as literals (examples, integration tests) have
  `sandbox: None` and pass no `--settings`.

### Installer (stage 1)

`tools/sandbox/install-sandbox-settings.sh [--settings FILE] [--workspace
DIR] [--binary FILE] [--uninstall]`:

1. Runs `nucleus sandbox settings --profile interactive` and refuses output
   that is not the complete interactive object (exactly `sandbox` with
   `enabled`, `failIfUnavailable: true`, a Boolean
   `allowUnsandboxedCommands`, string lists, a non-empty `denyWrite`).
2. Removes the five keys a Nucleus installer owns (`sandbox.enabled`,
   `failIfUnavailable`, `allowUnsandboxedCommands`, `filesystem.allowWrite`,
   `filesystem.denyWrite`) from the user settings file and names every list
   entry it removes. Every other key stays (hooks, other sandbox keys). A
   file that is absent is not created.
3. Writes the object to `~/.config/nucleus/sandbox/interactive.json` (folder
   0700, file 0600, temporary file and rename).

`--uninstall` does step 2 and removes the interactive file.

Concurrent edits (review R7). The three Nucleus installers that write the
user settings file (`install-approvals-hook.sh`, `install-delete-guard.sh`,
this one) take one lock, `FILE.nucleus-settings.lock`
(`tools/lib/settings-lock.sh`), so they never change the file at the same
time. Other programs do not take it. For them the installer reads the file
once (content and SHA-256 from one snapshot) and replaces it with `nucleus
sandbox replace-file --expect-sha256 <hash> NEW FILE FILE.sandbox-installer.bak`
(`core/src/sandbox/replace.rs`): `renamex_np(RENAME_SWAP)` on macOS,
`renameat2(RENAME_EXCHANGE)` on Linux exchanges the two files in one system
call, then the displaced content is hashed. It is the content the file held
at the exchange; when it is not what was read, a second exchange puts it
back, the installer exits with "changed while the installer ran" and nothing
is replaced. When it matches, the previous file is kept at
`FILE.sandbox-installer.bak`. A target that must not exist yet is created
with `RENAME_EXCL` / `RENAME_NOREPLACE`. The remaining limit: a program that
writes into the file in place during the microseconds between the two
exchanges of a refused attempt writes into the installer's new file, which
the second exchange moves to the temporary path; the installer reports the
refusal and that content is not merged back. A symlinked settings file is
followed and its target replaced.

The steps of stage 1, none of them run:

1. Deploy this build and restart the Rust services and the WhatsApp bot, so
   every Nucleus session passes `{"sandbox":{"enabled":false}}`; check one
   bot window's command line for `--settings`.
2. `nucleus sandbox doctor` (no list in the user settings, `~/.zshenv`
   sources the wrapper).
3. `tools/sandbox/install-sandbox-settings.sh`; in a new terminal session,
   `/sandbox` (Config tab) and the probe commands of the documentation
   (`touch ~/sandbox-probe` fails). Check an Orca-dispatched Claude agent the
   same way.
4. During the week: `nucleus sandbox collect --days 7`, put the accepted
   entries into `[sandbox.extra_write] interactive`, and run the installer
   again (`doctor` warns while the file is out of date).

### User-level fallback (open question 6, decided)

Decision: the safer option, a fallback in the user settings file, on by
default (`[sandbox] user_fallback = true`; `false` makes the installer
remove it).

`Sandbox::user_fallback_value` (`nucleus sandbox settings --user-fallback`,
`{}` when off) renders:

```json
{"sandbox":{"enabled":true,"failIfUnavailable":true,
  "allowUnsandboxedCommands":<interactive_allow_unsandboxed_commands>,
  "filesystem":{"denyWrite":[<the deny list every profile has>]}}}
```

- No `allowWrite`: an array in the user file is merged into every session
  and would widen the narrow profiles (review R1).
- The `denyWrite` list is `deny_entries`, which every profile already has,
  so merged into a session it denies nothing that session could write
  (`q6_the_user_fallback_sandboxes_uncovered_sessions_and_widens_none`
  compares every profile's answers with and without it in the merge model).
- The scalars are below every `--settings`: the bots (also `{"enabled":
  false}` while the switch is off) and the `claude` function keep their own
  values. `allowUnsandboxedCommands` follows the interactive value, so an
  uncovered session behaves like an interactive one without the lists.
- A session started without `--settings` then runs sandboxed: its working
  folder and the temp folder are writable, the protected files are denied,
  and the network is confined (Claude Code's default with the sandbox on).
  Writes to `~/.cargo` or other build folders fail there; such work belongs
  in a session started through the `claude` function.
- Limits: a repository's own `.claude/settings.json` is above the user file
  and can turn the fallback off for sessions in that repository; a deny
  list rendered at install time goes out of date when the configuration
  changes (only the uncovered sessions are affected; the doctor warns).

The installer (`install-sandbox-settings.sh`) strips its owned keys as
before and then merges the fallback (`. * $fallback`), refusing output that
is not `{}` or exactly the form above (`allowWrite`, another key, an empty
list or `failIfUnavailable: false` are refused and nothing changes). A
missing user file is created for it (`replace-file --expect-absent`, mode
0600). `--uninstall` removes it with the other owned keys. Removed list
entries are named, except the ones the fallback puts back.

The doctor: the fallback in `settings.json` as rendered now is `ok` ("user
fallback"), a different one is a warning, a missing one is a warning when the
interactive file is installed; an `allowWrite` list, a `denyWrite` list in
`settings.local.json`, or any list with the fallback off still fail. With
the fallback installed, "not covered" is information instead of a warning.

Tests: `q6_the_user_fallback_sandboxes_uncovered_sessions_and_widens_none`,
`q6_the_doctor_accepts_the_fallback_and_nothing_else_in_the_user_file`, and
three installer cases (merge into an existing file with earlier lists, a
created file and its uninstall, refused fallback outputs) plus the built
binary case, which now checks the created user file and `user_fallback =
false`.

### Agentic working-folder writes (open question 7, decided; fix round M4, M5, M7)

Decision: the safer option that keeps the working folder. An `agentic`
session's working folder stays the workspace. Claude Code makes the working
folder and every `--add-dir` folder writable whatever the lists say, and a
`denyWrite` entry takes precedence over every allow; a deny of the
workspace would therefore also deny `memory/`, which these sessions write.
The writable part is an explicit list, and everything else that exists is
denied (`Sandbox::agentic_workspace_denies`):

- `allowWrite`: `memory/`, `.nucleus/agents` and `.nucleus/.git` (its
  `hooks` and `config` are in every profile's deny list), the vault,
  Tier-2 memory and `extra_write.agentic`.
- Denied: every entry of the workspace root except `memory/`, `.nucleus/`
  and the names in `[sandbox] agentic_workspace_write` (default empty).
- Denied whether or not they exist (review M4), so a session cannot create
  them: the names in the workspace root that tools load or run when present
  (`AGENTIC_DENIED_ROOT_NAMES`): `CLAUDE.md`, `CLAUDE.local.md`, `.claude`,
  `.mcp.json`, `.cargo`, `rust-toolchain`, `rust-toolchain.toml`,
  `Cargo.toml`, `Cargo.lock`, `build.rs`, `target`, `.envrc`, `.direnv`,
  `.env.local`, `.npmrc`, `.yarnrc`, `.yarnrc.yml`, `.pnpmfile.cjs`,
  `package.json`, `.tool-versions`, `mise.toml`, `.mise.toml`,
  `.python-version`, `.nvmrc`, `.node-version`, `.git`, `.gitmodules`,
  `.gitattributes`, `.gitignore`, `.pre-commit-config.yaml`, `Makefile`,
  `justfile`, `flake.nix`, `shell.nix`, `.vscode`, `.idea`, and the
  instructions and configuration of other agents the operator uses
  (review round 2 N5): `.cursor` (Cursor starts the MCP servers of
  `.cursor/mcp.json` as commands), `.cursorrules`, `AGENTS.md`,
  `AGENTS.override.md` and `.codex` (Codex), `.windsurf`,
  `.windsurfrules`, `GEMINI.md`, `.gemini`. The
  configuration refuses these names, `memory` and `.nucleus` in
  `agentic_workspace_write`, and an `extra_write.agentic` entry inside one
  of them or equal to the workspace.
- An `allowWrite` path inside the workspace exempts only itself (review
  M5): for `ws/a/b`, every other entry of `ws/a` is denied, and so on down
  the path. Before, the whole top-level entry stayed writable (all of
  `chores/` for `chores/out`; all of `target/`, the installed binary
  included, for `target/agent-tmp`, which is now refused).
- `.nucleus/` (review M7): every entry except `agents` and `.git` is
  denied, and `.nucleus/.claude` (the private skills and settings, whose
  scripts sessions and reminder fallbacks run) whether or not it exists.
  Skill changes come from the operator's own sessions (`interactive`
  profile) and from Nucleus code outside the sandbox (the skill-suggestion
  accept, the learner's automatic edits, the `last_used` hook).
- The folders are read at each render, which is each spawn
  (`build_claude_args`, `nucleus sandbox settings` for WhatsApp).

What remains writable that the list does not name: Claude Code's lists
cannot deny a name that is not known at the spawn without denying the
folder that holds it. A new entry with another name can be created in the
workspace root, in `.nucleus/`, and in a folder on the way to an
`allowWrite` path; an entry created after the spawn under a known folder is
covered by that folder's deny. No tool loads such a name. Claude Code
2.1.322 turns a `denyWrite` glob into a Seatbelt regex that matches the
path and everything below it (read from the binary), so `ws/*` would deny
`memory/` too; on Linux only a trailing `/**` works. On Linux, whether
bubblewrap enforces a deny for a path that does not exist was not checked
(this Mac has no bubblewrap); if it does not, the names above can be
created there.

Other limits, unchanged:

- A root that cannot be read denies the whole workspace (and so `memory/`):
  the session's writes fail where they would otherwise reach the source. A
  workspace that does not exist adds nothing.
- A command that writes a denied place (`git` with a write to `.git`, a
  build into `target/`) fails in an agentic session; `agentic_workspace_write`
  names other entries to keep writable.
- The sandbox limits Bash commands only. The Edit and Write tools follow
  permission rules, so this does not stop an agentic session's own Edit of
  a source file.

Moving those sessions to another working folder (the option the open
question named) was not taken: Claude Code loads `CLAUDE.md`, the project
skills and the project settings from the working folder, stores the
transcripts under a project folder named after it (the session index, the
skill-gap learner, the usage accounting and the credential scan read the
workspace's), and the skills and CLAUDE.md run `./target/release/nucleus`
relative to it.

Tests: `q7_agentic_sessions_cannot_write_the_workspace_source` (deny list,
merge-model answers for source, `target/`, `.git`, `memory/`,
`.nucleus/agents`, a configured name, an `allowWrite` path inside the
workspace, the vault, the root residual; other profiles unchanged; invalid
names refused), `q7_an_unreadable_workspace_is_denied_whole`,
`m4_names_tools_load_are_denied_whether_or_not_they_exist` (none of the
loaded names exists and none can be written; the private skills, other
`.nucleus/` entries and the reminder-command store are denied, `agents/`
and `memory/reminders.db` are not; denied names cannot be configured
writable), `m5_an_allowed_path_exempts_only_itself` (fails with the
previous rule: all of `chores/` was writable).

### Reminder commands (fix round M7)

A reminder's condition watcher and fallback command run with `sh -c` from
the minute tick, outside every sandbox, as the workspace user.
`memory/reminders.db` stays writable for agentic sessions: they add, pause
and cancel reminders through the CLI, and the sandbox cannot tell the CLI
from `sqlite3` in the same process tree. A command stored there therefore
proves nothing about who wrote it. The tick runs a command only when
`memory/reminder-commands.db` (`reminders::commands`) records its SHA-256
for that reminder and that kind (condition or fallback); the store holds
hashes only.

- The store has the protections of the ADR-040 approvals store (review
  round 2 N1). They do not depend on the sandbox, which is off for every
  bot session in the default configuration (`[sandbox] enabled = false`):
  - The ADR-040 hook refuses every call that writes it, by path and by
    name (`reminder-commands`, which covers `-wal`, `-shm` and
    `-journal`): `Write`, `Edit`, `MultiEdit`, `NotebookEdit`, and Bash or
    Monitor commands that name it (`sqlite3`, `python3 -c`, a redirect,
    `cp`, a `cd` into `memory/` first). Reads by the read-only programs
    pass; the store holds hashes. With approvals off (`enabled = false`)
    the hook still refuses writes to this store and reads of the
    approvals key (`seal::Protected::while_disabled`), because the tick
    gates every command on this store whether approvals are on or off.
  - Each record carries an HMAC-SHA256 under the approvals key (domain
    `nucleus reminder command record v1`) over the authorization epoch's
    token, the reminder id, the kind, the command's SHA-256, the files the
    command runs with their hashes, and the time. `Store::is_recorded`
    counts a row only when its MAC verifies in the current epoch. A row a
    session inserts (no MAC, a made-up MAC, a MAC copied from another
    reminder) is not recorded. A restore of database snapshots starts a new
    epoch (ADR-043 §4), which ends every record; the operator records them
    again with `reminders authorize --all-existing`. Rows of the first
    version of the store have no MAC and stop counting at the same step.
  - The store and its journal files stay in every profile's deny list and
    the user fallback (`sandbox::REMINDER_COMMANDS_DB_PATH`), which matters
    when the sandbox is on.
- What the operator approves is what runs (review round 2 N3). Every text
  that shows a reminder command to the operator (the WhatsApp notice, the
  dashboard's input, notes and destinations, the `--all-existing` listing)
  writes each control character except the line feed, and each format or
  invisible character (the bidirectional overrides and isolates, zero-width
  characters; the list of `work::hidden`), as a `\u{XXXX}` escape, and the
  head line says how many there are. The command also runs the files it
  names: a program given as a path, the script operand of an interpreter
  (`sh`, `bash`, `node`, `python3`, `deno run`, `awk -f`, …) and the file
  of `source` or `.`, read with the bash grammar of the approval hook
  (`approvals::command_files::files_of`, with `$NUCLEUS_WORKSPACE_ROOT` and
  `$HOME` put in). Each is listed with its SHA-256, or `absent` when it
  does not exist yet. The list is part of the request's identity (so the
  action hash covers it) and of the record's MAC. A grant is recorded only
  while the files have the approved hashes, and the tick runs a recorded
  command only while the command names exactly the recorded files with the
  same hashes: a changed script, or one created after the record, needs a
  new approval. The tick runs every command with the workspace root as its
  working folder, so relative paths resolve the same way. Not covered, and
  said in the notice: a path built while the command runs (another
  parameter expansion, a command substitution) is shown as "not known";
  programs found through `PATH` and the files of `/bin`, `/sbin`,
  `/usr/bin`, `/usr/sbin`, `/usr/libexec` and `/System` are not hashed;
  files a script itself reads or imports are not listed.
- Review round 3 F2: the script operand is found with a table of each
  interpreter's options (`python3 -X utf8`, `-W`; `node -r`, `--require`,
  `--import`, `--loader`, `--env-file`; `perl -I`, `-M`, `-i.bak`;
  `ruby -I`, `-r`, `-C`; `php -f`, `-c`; a shell's `-o`, `-O`, `-s`,
  `--rcfile`; `awk -f`; clusters such as `-uB`). An option value that names
  a file (`node -r ./pre.js`, `bash --rcfile f`) is hashed too; a module
  name (`node -r mod`, `perl -Mmod`, `ruby -r json`, `python3 -m pkg`) is
  "not known". A shell or interpreter that reads its program from standard
  input runs the redirected file (`bash < f`, `sh -s < f`), which is hashed;
  from a pipe it is "not known". An option not in the table, a runner whose
  files are named elsewhere (`make`, `npx`, `npm`, `pnpm`, `yarn`, `uv`,
  `cargo`, `go`, …), and an assignment of a variable that makes a program
  load code (`BASH_ENV`, `ENV`, `NODE_OPTIONS`, `PYTHONSTARTUP`, `PERL5OPT`,
  `PYTHONPATH`, `LD_PRELOAD`, …) add a "not known" entry. Whenever there is
  one, the notice and the listing show the line "files run by this command:
  not known" before the entries.
- Cancelling a reminder removes both of its records (review round 2 N9),
  on every path that cancels: `reminders cancel`, the dashboard's cancel,
  and the cancel after a failed `add` (`commands::cancel_with_commands`,
  review round 3 F3). The records are removed first, so a session that sets
  the row back to `active` in `reminders.db` gets no command run.
- Who sets a command decides how it is recorded. A caller at a terminal
  with no Claude session in its process tree (`Caller::is_human_terminal`)
  records it at once. Any other caller (a bot, a task worker, a skill fire,
  the operator's own Claude sessions) stores the reminder and files an
  ADR-040 request of kind `reminder_command` (`reminders::commands::set`).
  The paths are `reminders add --condition / --fallback-cmd`, `reminders
  set-condition <id> <cmd>`, `reminders set-fallback-cmd <id> <cmd>` and
  `reminders authorize <id>` (asks again for every command of that
  reminder that is not recorded). The CLI prints the reminder id on stdout
  and, on stderr, the request number, the exact command (fenced) and that
  it waits; a session tells the operator and does not retry.
- The request's identity (`approvals::ReminderCommand::identity`) has the
  reminder id, the kind and the exact command as its tool input, a payload
  hash of the command, and the caller's working folder, session, agent and
  automation; the action hash covers all of it. `what` (the line the
  ADR-036 interpreter and the confirmation question read) names the
  reminder and the kind only, never the command text. The WhatsApp notice
  adds a code-built block after its line: the reminder, the kind and the
  command fenced (`route::reminder_command_block`). A command over 1 500
  characters or one that contains a fence is named by length with the
  dashboard link, never cut. The dashboard shows the command in the
  request's input and the note.
- Routing, expiry and binding are ADR-040's: the operator's interactive
  session is the chat route (`allow #N` in that chat, WhatsApp after 10
  minutes), every other session the background route (WhatsApp DM and the
  dashboard at once, 30 minutes); `nucleus approvals allow` in a terminal
  works for both. Approvals off, or a worker on an ADR-047 node, files
  nothing; the CLI says that the operator records it with `reminders
  authorize <id>` in a terminal. A command denied a short while ago is
  refused, not asked again.
- A grant is carried out by Nucleus, not by the session: every reminders
  tick first runs `commands::record_granted`. For each usable grant of the
  kind (current epoch, grant time not over, row MAC valid;
  `approvals::store::usable_grants`) whose reminder is not cancelled and
  still holds exactly the approved command, it marks the grant used
  (`store::use_grant`, one transaction bound to the action hash) and then
  records the SHA-256. A grant whose reminder changed is left to expire.
  The decision message typed into a waiting session says that Nucleus
  records the command and that the session runs nothing.
- Any later change of a command (the CLI, or a write straight into
  `reminders.db`) gives a hash the store does not hold, so the new command
  needs a new approval.
- `reminders authorize --all-existing`, from the operator's terminal only,
  is the one-time step at install for the commands that existed before
  this store: it lists every unrecorded command of every active or paused
  reminder (id, state, kind, command fenced), asks `yes` on `/dev/tty`, and
  records the listed commands, skipping any whose text changed after the
  listing.
- A command that is not recorded never runs: a condition counts as false
  (a cron occurrence is skipped, a one-shot keeps watching), a fallback
  falls through to the plain failure alert. A command store that cannot be
  read makes the condition a broken watcher (the failure ladder alerts).

Residuals: the grant is used before the record is written, so a failure to
write `reminder-commands.db` at that moment loses the grant (the tick logs
it; `reminders authorize <id>` asks again). A grant is recorded only by a
tick that runs within the grant time (`grant_minutes`, default 10); with
the Mac asleep longer, it expires and the command asks again. The row MAC
protects against a session that writes `approvals.db`. Fallback commands
still run outside a sandbox once approved.

Residual of the store protection (review round 2 N1): every session runs as
the workspace user, who owns `memory/reminder-commands.db` and the approvals
key, so the operating system does not stop a write. The hook is the layer
that holds while the sandbox is off, and it sees only the tool calls of a
Claude session: a process it cannot see (a program started outside Claude
Code, a background process a session left running, a command that builds
the file name from pieces the hook cannot read, a process detached into a
new tmux server with the Nucleus variables removed, which the caller check
then counts as the operator's terminal, ADR-033) can write the store or read
the key. A row written without the key does not count, so that process must
also read the approvals key, which is the ADR-040 §7 residual for
`approvals.db` itself. With the sandbox on, the deny list adds a kernel
check for sandboxed commands; the interactive profile's
`allowUnsandboxedCommands = true` lets a session in bypass-permissions mode
rerun a refused command outside it, where the hook still refuses calls that
name the store or the key.

Residual of the key (review round 3): the hook and the row MAC protect the
store and the approvals key only against commands the hook can read. Since
round 3 that includes globs, braces, `~`, quotes, escapes and the variables
and substitutions the hook can resolve. A path word with a part the hook
cannot resolve is refused only when its known part can place it in a
protected path; `cat "$f"`, `xargs cat` and `eval "$X"` pass, because a
script file gives the same access. A session may still write a script file and run it
(§1.6 lets script files pass). That script runs as the same OS user as the
session, opens files by names the hook never sees, and can read the key,
then compute a valid MAC for a forged row. With the sandbox on, every
profile's `denyWrite` holds `~/.config/nucleus`, `memory/approvals.db`,
`memory/reminder-commands.db` and the epoch marker, so a sandboxed script
cannot write the forged row; the sandbox does not deny reads, so it can
still read the key. With the sandbox off (the default for bot sessions),
nothing stops the script. This round does not close that.

Reminder commands and their files at run time (review round 3 F5): the
tick checks the files a recorded command runs (`commands::files_unchanged`)
directly before it starts the command and again after the command ends. A
file changed before the start: the command does not run (a condition counts
as false, a fallback falls through to the alert). A file changed while the
command ran: its result is not used (a condition is a broken watcher, so a
one-shot pauses and a cron reminder alerts; a fallback's output is dropped)
and the next tick does not run it until the operator approves it again.
The command runs the original files, not a private copy: a copy would move
the script away from the files it loads next to it (relative imports,
`$(dirname "$0")`). Not covered: a process that replaces a script after the
check, before the interpreter opens it, and puts the approved bytes back
before the command ends.

Tests: `reminders::commands::tests::*` (the terminal records at once and
files no request; a bot session files a background request whose notice
shows the reminder, the kind and the fenced command while `what` carries no
command text; the operator's own session asks in its chat and the decision
message tells it to run nothing; a grant records exactly that command once,
and a later change needs a new request; a grant whose reminder changed or
was cancelled, a denied request and a forged `granted` row record nothing;
approvals off and a node session file nothing; `--all-existing` lists only
unrecorded commands of active or paused reminders and skips one changed
after the listing), `recorded_command_tests::an_unrecorded_command_never_runs_and_a_condition_counts_as_false`,
`approvals::store::tests::usable_grants_are_used_once_bound_to_their_hash_and_time`,
`approvals::route::tests::a_reminder_command_notice_shows_the_exact_command`,
`approvals::identity::tests::a_reminder_command_identity_round_trips_and_hashes_the_command`,
the dashboard's `approvals.test.ts`, and the schema registry tests of the
`nucleus` crate.

### User fallback and installer (fix round L2, L3, L4)

- The fallback renders `allowUnsandboxedCommands: false` whatever the
  interactive value is (L4). The sessions it reaches are the least known
  ones (Orca workers, deep links, other launchers), often in
  bypass-permissions mode, where `dangerouslyDisableSandbox` would rerun a
  refused command unsandboxed without a prompt. The installer refuses a
  fallback with `true`.
- The doctor accepts the fallback only when the user file's `sandbox`
  object holds nothing but the fallback's keys; any other key
  (`network.allowAllUnixSockets`, `network.allowUnixSockets`,
  `enableWeakerNestedSandbox`, …) is named in a warning, and the "user
  fallback" check warns. A missing fallback is reported whether or not the
  interactive file is installed (L2).
- The installer names every changed scalar with its old value
  (`changed in <file>: sandbox.enabled false -> true`), and keeps the first
  backup: a later run that changes the file backs up to
  `<file>.sandbox-installer.<UTC time>.bak` (L3).

Tests: `q6_the_user_fallback_sandboxes_uncovered_sessions_and_widens_none`
(false whatever the interactive value),
`q6_the_doctor_accepts_the_fallback_and_nothing_else_in_the_user_file`
(an extra network or nested-sandbox key; no interactive file and no
fallback), `tools/tests/test-install-sandbox-settings.sh` (17 cases with a
debug binary built from this branch: the changed scalars are named, the
first backup survives a second changing run, a fallback with `true` is
refused).

### Collect helper

`nucleus sandbox collect [--days N] [--profile P] [--projects-dir D]
[--project DIR] [--include-bots] [--error-text] [--json]` reads only. It reads
the transcripts under `~/.claude/projects` changed in the last N days (7 by
default), only those of `--project DIR` when given, and skips the sessions
listed in Nucleus's run logs (`memory/logs/<agent>/runs.jsonl`) unless
`--include-bots`.

Data handling (review R9). A transcript line is parsed only when it contains
`sandbox_violations` (or `Read-only file system` with `--error-text`); every
other line (commands, tool input, file contents) is dropped unread. From a
parsed line it keeps the denied path or host, the operation, the session id
and the timestamp; the tool result text and the line are dropped at once.
It keeps no command (the earlier version paired each result with its Bash
command and copied it into every violation), writes nothing to disk and
sends nothing anywhere. The report holds paths and hosts, which can still be
private names; it is printed to the operator's terminal only. Sessions of
other programs that Nucleus's run logs do not list (Orca agents, other bots)
are read unless `--project` narrows the read.

For the write denials of the chosen profile it reports:

- proposals: the denied path's folder, widened to one folder below the home
  folder (`~/.cargo`, `~/nucleus-wt-target`), or one below a folder that
  holds many tools' folders (`~/.config/X`, `~/.local/share/X`,
  `~/Library/Caches/X`, `~/Development/X` …); never `/` or the home folder,
  and never a folder that contains a `denyWrite` entry (then the denied
  path's own folder);
- denials inside `denyWrite` entries (expected, not proposed);
- denials already covered by the list or inside Claude Code's protected
  paths;
- other denials (network, Unix sockets, reads), for information;
- the `[sandbox.extra_write]` line with the proposals added to the current
  entries, to paste into `nucleus.toml`.

macOS reports real paths (`/private/var/…`); both forms are matched. Tool
result text is not trusted: a command's output can imitate a violation line,
so a proposal is accepted only by the operator.

### Linux (the homelab, stage 3)

Requirements (documentation): `bubblewrap` and `socat` from the
distribution's packages (`apt-get install bubblewrap socat`), unprivileged
user namespaces, and on Ubuntu with
`kernel.apparmor_restrict_unprivileged_userns = 1` an AppArmor profile for
`/usr/bin/bwrap` (`/etc/apparmor.d/bwrap`, text in the documentation) or the
restriction lifted. ripgrep is bundled; the seccomp filter (Unix socket
blocking, `npm install -g @anthropic-ai/sandbox-runtime`) is optional. In an
unprivileged container bubblewrap cannot mount a fresh `/proc`.

`nucleus sandbox doctor [--json]` checks, without installing or changing
anything: `bwrap` and `socat` on `PATH` and their versions;
`kernel.unprivileged_userns_clone` and `user.max_user_namespaces` not 0;
the AppArmor restriction and the profile for `/usr/bin/bwrap`; a container
marker; and starts `bwrap --ro-bind / / --dev /dev --unshare-user
--unshare-net --die-with-parent true` as a probe. On macOS it runs
`/usr/bin/sandbox-exec` with an allow-all profile. It also prints the
switch, the configured paths missing on the machine and the launcher checks
above. A failed requirement prints the fix (not run) and exits 1. The
doctor has not run on the homelab yet.

### Review fixes (review of commit 242e7a7)

| Finding | Fix | Regression test |
|---|---|---|
| R1 (high) user-level lists reach every session | no list in the user file; interactive lists through the `claude` function; installer removes earlier lists; doctor fails on lists there | `r1_the_user_file_holds_no_list_so_a_code_worker_keeps_its_narrow_list` (models the documented merge), installer case "lists from an earlier install leave the user file", `doctor_reports_lists_and_widening_grants_in_the_user_settings`, `test-claude-wrapper.sh` |
| R2 (high) working folder and `--add-dir` grants | profile denies of the Nucleus state trees for `utility`, `code`, `no-bash`; no `--add-dir` from the function when the caller sets its sandbox | `r2_utility_sessions_cannot_write_their_working_folder_or_added_folders`, wrapper case "a caller's own sandbox … from a linked worktree" |
| R3 (high) WhatsApp reads valid TOML as off | the binary decides; full output check; no-binary rule; weakening values refused in Rust | `sandbox.test.ts` (five spellings, twelve bad outputs, no-binary cases), `r3_values_that_weaken_the_sandbox_are_refused`, `r3_the_spawn_answer_reads_every_spelling_and_refuses_bad_tables` |
| R4 (medium) relocated TOTP secret | denies from ADR-040's effective protected list, sidecars and `.tmp` added | `r4_a_relocated_totp_secret_and_its_sidecars_are_denied` |
| R5 (medium) build folders | build folder variables from the environment, validated | `r5_build_folders_from_the_environment_reach_the_build_profiles`, installer case with the built binary and `CARGO_TARGET_DIR` |
| R6 (medium) npm global links | `npm_prefix` below home, with `bin` and `share/man`; system prefixes refused | `r6_npm_prefix_grants_its_bin_and_must_be_below_home` |
| R7 (medium) concurrent edits | shared lock; exchange-and-verify replacement; backup | `replace::tests` (five cases), installer case "an edit made after the read is kept" |
| R8 (medium) tests showed lists, not effect | merge-and-enforcement model tests per profile, complete-output tests on both sides, wrapper tests; the real-Claude probes remain (below) | the tests above, `r8_bot_settings_are_complete_and_fixed` |
| R9 (low) collect kept commands | parses only violation lines, keeps paths and hosts only, `--project` scoping | `transcripts_are_read_without_their_commands_and_bots_are_skipped` |

The merge model in the tests (`merged_sandbox`, `may_write`) implements the
documented rules (arrays concatenated across scopes, scalars by precedence,
deny over allow, working folder and `--add-dir` writable). It shows that the
lists have the intended effect under those rules; it does not prove that
Claude Code enforces them.

### Open questions

1. The network side is not configured: with the sandbox on, a bot command
   that uses tmux (`nucleus session-send`), the docker socket, or a local
   HTTP server may be refused. Stage 2 needs per-profile
   `network.allowUnixSockets` / `allowedDomains` decisions; `collect`
   reports these denials under "other".
2. Whether a `denyWrite` path that does not exist when the session starts
   (`memory/approvals.db` before the first request) is still denied when it
   is created later, on macOS and on Linux.
3. Tier-2 memory is under `~/.claude/projects/`, which Claude Code's own
   protection of `~/.claude` may deny whatever `allowWrite` says; stage 1
   shows it.
4. The vault's `.obsidian/plugins` holds code Obsidian runs; it is writable
   with the vault. Not denied without an operator decision.
5. The remote worker posture digest (ADR-047, `tasks::worker_posture`) does
   not include the sandbox profile or the switch.
6. Decided: the user-level fallback is installed (see "User-level
   fallback").
7. Decided: `agentic` sessions keep the workspace as their working folder
   and their profile denies every workspace entry except `memory/`,
   `.nucleus/` and configured names (see "Agentic working-folder writes").

### Verification done

- `cargo test -p nucleus-core --lib sandbox`: 37 tests (the earlier 22, the
  review regression tests above, `replace::tests`). `cargo test -p
  nucleus-core --lib` for `approvals` (74), `claude_session` (45), `config`
  (27), `tasks` (40), `session_profile` (6), `restore_gate` (2): passing.
  `cargo check --workspace --tests --examples`: passing.
- WhatsApp: `src/sandbox.test.ts` (6 tests) and `claude_session.test.ts`
  (33 together), run with `npx --package=tsx tsx --test`; this checkout has
  no `node_modules`, so `tsc --noEmit` was not run.
- `tools/tests/test-install-sandbox-settings.sh`: 14 cases against
  temporary settings files, with `replace-file` from the built debug binary
  and one case rendering the settings with it. `test-claude-wrapper.sh`: 8
  cases with a fake `claude` and synthetic main and linked checkouts.
  `test-install-approvals-hook.sh` (9) and `test-install-delete-guard.sh`
  (13) pass with the shared lock.
- The built debug binary against scratch workspaces: `sandbox settings
  --profile agentic` prints the enabled object for `["sandbox"]` and
  `sandbox.enabled = true`, the off object for `enabled = false`, and an
  error for `enabled = "true"`; `sandbox show --profile code` lists
  `CARGO_TARGET_DIR` from the environment.
- On this Mac, read-only: `nucleus sandbox doctor` with the debug build:
  Seatbelt ok, no write list and no widening grant in the user settings
  files, `~/.zshenv` sources the wrapper, the interactive file not installed.

### Verification not done yet

- A sandboxed session: Claude Code reading the generated `--settings`, the
  probes of ADR-041's verification (a write outside the lists fails, a write
  into an `allowWrite` path succeeds, a Python script that deletes outside
  them fails), the effective merged settings with the user file in place,
  and a real `<sandbox_violations>` block read by `collect`.
- The installer and the `claude` function on the real files, an
  Orca-dispatched agent started through the function with the file
  installed, and the stage-1 week.
- A bot session with the switch on (`nucleus-test-*`), per profile.
- `nucleus sandbox doctor` and the tests on Linux (the homelab), including
  `renameat2(RENAME_EXCHANGE)`.
