# ADR-040 implementation notes

On 2026-12-03 the operator chose tailnet membership as the default protection
for dashboard reads (ADR-015). The tailnet is the trusted perimeter. The
operator treats a tailnet breach as a broader incident.
`[approvals.dashboard] reads = "open"` is the default.
`reads = "device"` keeps the 2026-11-20 private-read device policy.
Dashboard actions still require a fresh operator confirmation in either
mode. If no authenticator is available, the dashboard refuses the action and
points to WhatsApp for approval decisions.


Date: 2026-11-11
Relates to: [ADR-040](ADR-040-operator-approvals.md), [ADR-041](ADR-041-delete-guard-and-write-sandbox.md),
[ADR-043](ADR-043-update-generations-and-rollback.md), [ADR-046](ADR-046-what-needs-you.md),
[ADR-036](ADR-036-work-items-and-issue-pipeline.md), [ADR-033](ADR-033-turn-engine-and-task-ledger.md),
[ADR-015](ADR-015-nucleus-dashboard-unified-operator-app.md)

This file records what the build of ADR-040 decided where the ADR left a
choice open, how the parts fit, and what is open. The ADR remains the
authority on behaviour.

## Parts

| Part | Where |
|---|---|
| Request store (`memory/approvals.db`) | `core/src/approvals/store.rs` |
| Resolved action and hashes | `core/src/approvals/identity.rs` |
| Authorization epoch marker | `core/src/authz_epoch.rs` (one marker with ADR-043), read through `core/src/approvals/epoch.rs` |
| Approvals key, row MACs, sealed settings, protected paths | `core/src/approvals/seal.rs` |
| git's pre-push check | `core/src/approvals/prepush.rs`, `tools/hooks/approvals-pre-push.sh` |
| Recognising and resolving actions | `core/src/approvals/resolve.rs`, `core/src/approvals/shell.rs` |
| Hook logic (PreToolUse, UserPromptSubmit) | `core/src/approvals/hook.rs` |
| WhatsApp notices, typed decision messages, tick, ADR-046 lines | `core/src/approvals/route.rs` |
| TOTP (RFC 6238) | `core/src/approvals/totp.rs` |
| Passkeys (WebAuthn): verifier, store, enrollment, software authenticator for tests | `core/src/approvals/passkey/` (`mod.rs`, `cbor.rs`, `soft.rs`, `tests.rs`) |
| CLI `nucleus approvals …` | `core/src/cmd/approvals.rs` |
| WhatsApp answers through the ADR-036 interpreter | `core/src/work/decide.rs`, `core/src/work/pipeline.rs`, `core/src/work/store.rs` (v13) |
| Task workers waiting for an answer | `core/src/tasks.rs` (`Turns`, `follow`, `follow_remote`) |
| Task workers on another machine (ADR-047) | `core/src/approvals/remote.rs`, `core/src/node/server.rs` (approvals socket and routes) |
| Hook wrapper and installer | `tools/hooks/approvals-hook.sh`, `tools/hooks/install-approvals-hook.sh` (copies the wrapper, the pre-push check and the binary to `~/.local/share/nucleus/hooks`) |
| Dashboard API and operator confirmation | `nucleus-dashboard/api/src/handlers/approvals.rs`, `operator_gate.rs` |
| Dashboard page | `nucleus-dashboard/web/src/pages/ApprovalsPage.tsx` |
| Settings | `[approvals]`, `[approvals.dashboard]`, `[approvals.texts]` in `nucleus.toml`; `NUCLEUS_OPERATOR_EMAILS` in `.env`; sealed copy in `~/.config/nucleus/approvals-settings.seal` |

## Decisions taken at build time

### The store (ADR-040 footnote 4)

`memory/approvals.db`, written only through `nucleus_core::approvals::store`
(the hook, the CLI, the work tick, the dashboard: all the `nucleus` binary).
One row per request; one `BEGIN IMMEDIATE` transaction per transition, whose
`WHERE` re-checks the state it moves from. Lifecycle: `pending` → `granted` →
`used`, or `pending` → `denied` | `expired` | `ended` | `revoked`. Every
transition first closes what the epoch and the clock no longer allow
(`housekeep`). An `events` table keeps one line per transition; a `rules`
table holds the saved rules.

### Integrity of the store (review H3)

Sessions run as the operator's user and can write any file of the
workspace. Every request row, every saved rule and the epoch marker carry an
HMAC-SHA256 under the **approvals key**: 32 random bytes in
`~/.config/nucleus/approvals-key` (mode 0600, folder 0700), created on first
use by the hook, the CLI or the dashboard. The path is fixed in code; no
workspace file can point the hook at another key. The store recomputes a
row's MAC in the same transaction as every change, and verifies it before a
row is used: a grant, a saved rule, a recent denial, a pending request to
decide, and every row listed to the operator (the interpreter's list, the
dashboard, the WhatsApp escalation). A row that does not verify grants
nothing and is not shown; a decision on it is refused (`Tampered`). The MAC
covers every field that decides what a row allows and where its answer
goes (not the notice bookkeeping). The epoch marker carries a MAC over its
counter, token and start; one that does not verify fails closed until
`epoch bump`.

A key that is deleted is created again: every earlier row stops verifying
(denial of service only). A session that can read the key can forge MACs:
that is the sandbox's `denyRead` (below). A session that copied a row or
the marker while they were valid can write the copy back; the MAC verifies.
It gains at most one more run of an action the operator approved, within its
grant time, or an earlier epoch: recorded as a residual in ADR-040 §7.

### Sealed settings (review H3)

`nucleus approvals seal` (the operator's terminal; a TOTP code once a
secret exists) writes the settings that decide approvals to
`~/.config/nucleus/approvals-settings.seal` with their MAC: `enabled`, the
times, `bulk_mail_threshold`, `form_sites`, every operator address
(`NUCLEUS_OPERATOR_EMAILS`, `NUCLEUS_PERSONAL_EMAIL`,
`NUCLEUS_GMAIL_ACCOUNT`), and the dashboard's confirmation method, unlock
time and TOTP secret file. `Settings::load` replaces the workspace's values
with the sealed ones (`seal::overlay`), so the hook, the dashboard, the CLI
and the work tick all use them. A seal that does not verify keeps approvals
on with the default times and turns the dashboard confirmation off (fail
closed). Without a seal the workspace's values apply, and the hook refuses
writes to `nucleus.toml` and `.env`; once sealed, both files may be edited
(they no longer change approvals) and a change takes effect at the next
`seal`.

### Protected paths and the sandbox (review H3)

Which layer covers each file until the ADR-041 write sandbox is rolled out:

| File | Approval hook (now) | Delete guard (ADR-041 layer 1) | Sandbox (ADR-041 layer 2, to add) |
|---|---|---|---|
| `memory/approvals.db*`, `memory/authorization-epoch` | refuses Write/Edit/NotebookEdit and commands that name them (except read-only programs) | add to `protected` in `~/.config/nucleus/delete-guard.toml`; deletes are listed | `denyWrite` |
| `nucleus.toml`, `.env` | refused while unsealed | `protected` | `denyWrite` (optional once sealed) |
| `~/.config/nucleus/approvals-key`, `approvals-settings.seal`, the TOTP secret and its `.state`, `approved-files/` | refuses reads and writes, by path and by name | `protected` | `denyRead` and `denyWrite` |
| `~/.local/share/nucleus/hooks` (hook binary, wrapper, pre-push check) | refuses writes | its own guarded folder | `denyWrite` |
| `…/.claude/settings*.json` | refuses writes | its own guarded files | `denyWrite` |
| `~/.config/git/hooks` (the global `core.hooksPath`) | refuses writes and `git config … core.hooksPath` | `protected` | `denyWrite` |

The hook's refusal reads a Bash or Monitor command the way the shell will
(review round 3 F1, `approvals::expand`): every argument and every
redirection target (any descriptor, `&>`, `>&file`, a command with only
redirections, the redirections of a group or loop) after quote and escape
removal, ANSI-C quotes, brace expansion, `~` and `~user`, the variables the
command text itself sets before the word (assignments, `export`, `for`
loops, with the values of every branch and loop pass), `$HOME`, `$PWD`,
`$USER`, `$TMPDIR`, `$NUCLEUS_WORKSPACE_ROOT` and `$CLAUDE_PROJECT_DIR` from
the hook's environment, and command substitutions whose output is fixed
(`cat` of a here-document, `echo`, `printf`, `pwd`, `basename`, `dirname`;
`mktemp` and `date` as a name pattern). Relative words are resolved against
every folder the command may have changed to (`cd`, `pushd`, `CDPATH`). A
glob is matched against every protected path whether the file exists or
not, and expanded against the file system with symbolic links followed. A
word with a part only known when the command runs (another variable, a
substitution, the input of `xargs`) is refused only when its known part can
place it in a protected path: a literal or glob part that matches across a
`/` of a protected path (`~/.config/nucleus/$X`, `$D/approvals-key`,
`memory/reminder-command$Y`), or a folder the command changed to that holds
a protected file (`cd ~/.config/nucleus && cat "$f"`); a word with no known
part (`"$f"`, `$(git ls-files)`, xargs input) passes, as a script file does
(ADR-041 notes, "Residual of the key"). A command that does not parse as
bash and code the hook cannot read (`eval "$X"`, `sh -c "$C"`, an
unreadable script) are refused only when the command text names a protected
file or folder. Programs that never open their
operands (`echo`, `printf`, `test`, `ls`, `stat`, `cd`, …) have only their
redirections checked; a `find -exec` with `{}` is refused when a protected
path is inside a folder find searches. The same check runs with approvals
off for the files that stay protected then (`Protected::while_disabled`:
the reminder-command store, the epoch marker and its lock, the key). Not
read: a value a shell profile gives one of the environment variables above,
zsh options that change globbing set by a profile, and paths a program
builds itself (inline interpreter code, a script file, a program that reads
file names from its input or from an option such as `tar -C`); those are
the sandbox's case. Hooks run outside the sandbox and keep their access to
the key, the store and the secret.
These are sandbox settings to add during the ADR-041 §3 rollout; this build
does not change any settings file.

### The hashes (ADR-041 footnote 4)

SHA-256, hex. The **action hash** is computed by the store over the
canonical JSON (keys sorted at every level) of the resolved action:
kind, tool name, full tool input, destinations, payload part hashes, working
folder, session id, agent, page origin and field-values hash. The
**manifest hash** is over the sorted manifest lines. Both carry a domain
prefix (`nucleus approval action v1`, `nucleus approval manifest v1`).

The store computes both hashes itself from the fields it is given and
stores the canonical JSON next to them. A caller can therefore never record
a hash that differs from what the operator is shown: the dashboard and
`nucleus approvals show` render exactly what was hashed.

A grant is matched by its hashes (which bind the session and the working
folder), not by the request number. An attempt that carries a number
(`DeleteRequest.request`) is logged; it cannot widen a grant.

### The authorization epoch (ADR-043 §4)

ADR-040 and ADR-043 share one marker, `memory/authorization-epoch.json`,
written only by `nucleus_core::authz_epoch` (integration of 2026-11-11). It
holds a counter, a 64-hex random token, the start time, a MAC under the
approvals key over the three, and the history of changes. It is not a
database, so ADR-043's snapshots never contain it.

- Every approval request records the token; a grant from another epoch is
  never used and a pending or granted request from another epoch is closed
  as `revoked` (its session gets a typed note).
- ADR-036 confirmations, approval confirmations included, record the counter
  (`work.db` migration 15) and are open and claimable only in that epoch;
  the work pipeline also closes those created before the epoch started.
- `authz_epoch::bump` is the one way to start an epoch. ADR-043's restore
  calls it before it writes a database (journalled; a recovery repeats it),
  and `nucleus approvals epoch bump` calls it for the operator. A restore
  therefore ends every outstanding grant, request and confirmation at once
  (`work::pipeline::tests::a_restore_invalidates_every_approval_grant_request_and_confirmation`,
  and the rollback flow test that compares the token before and after).
- The token is random, so a bump never yields an earlier token, even when
  the marker file came back from a backup. A missing marker is epoch 0
  (created with a token on the first approval request); one that does not
  parse or verify fails closed until a bump, which then continues the
  counter above the wall clock so no earlier counter value comes back.

### Recognising the actions

- **Commands.** Every tool that runs a command (`Bash`, `Monitor`,
  `PowerShell`, any non-MCP tool whose input has a `command` string) is read
  as Bash, whatever its words: the cheap pre-filter no longer looks for
  keywords (review H4, H5, T1). The installer's matcher is `*`. Commands are
  parsed with brush-parser 0.4 (`shell.rs`): every simple command in lists,
  pipelines, subshells, groups, loops, conditionals, function bodies,
  command and process substitutions; literal `eval`, `sh|bash|zsh|dash -c`,
  `env -S`, `ssh HOST CMD`, `tmux new-session|new-window|split-window|
  respawn-pane|run-shell CMD`, `script -c`, `flock -c`, `su -c`, `watch`,
  `at`/`batch` input, shell script files (`bash FILE`, `source`, `.`), the
  commands of `find -exec` and `xargs` (whose input adds an unknown
  argument); wrappers `command exec nohup builtin time caffeinate sudo doas
  nice stdbuf ionice setsid unbuffer chronic chrt taskset torsocks
  proxychains firejail systemd-run busybox toybox strace ltrace faketime
  timeout flock env`. Interpreter code (`python -c`, `perl -e`, `node -e`,
  `ruby -e`, `php -r`, `osascript`, `pwsh -c`, and their script files) is
  scanned: code that runs git push or sends mail is refused. A command
  whose name is not literal is refused when it mentions git, push or mail.
- **git push** (also `send-pack`, `subtree push`, `lfs push`, and aliases
  of push). A git command whose subcommand is not literal is refused, and so
  is a push with `--no-verify`, `-c core.hooksPath=…`, `--config-env` or a
  `GIT_*` variable. `-C`, `--git-dir`, `--work-tree` and `-c` are passed to
  the read-only git the hook runs. The resolved action names the remote,
  its push URL (`git remote get-url --push`, which applies `pushurl` and
  `insteadOf`), and every ref update as `push-target <url> <sha> <ref>`:
  explicit refspecs (`SRC[:DST]`, deletes), `--all`/`--branches`/`--tags`/
  `--follow-tags`/`--mirror`, or with no refspec the branch `push.default`
  pushes (`branch.<b>.pushRemote`, `remote.pushDefault`,
  `branch.<b>.remote`; `simple`/`current`/`upstream`). Configured
  `remote.<r>.push` refspecs without an explicit `SRC:DST`, `push.default =
  matching|nothing`, patterns and a detached HEAD are refused. The whole
  `remote.*`/`branch.*`/`push.*`/`url.*` configuration is a payload part, so
  a changed URL or refspec is a new action (review H6).
- **git's pre-push check** (`prepush.rs`). Git runs it for every push,
  whatever spelling reached it. The operator's terminal pushes freely. Any
  other caller pushes only when a push approval the PreToolUse hook used in
  the last `grant_minutes` covers exactly the URL and every `(commit, remote
  ref)` git reports (each approval covers one push), or when the check's
  own request for exactly those updates was approved. The commit pushed is
  the approved one: a ref moved after the approval is refused (review M3).
  A request the check made itself covers its one push when its grant is
  used and is never claimed again (fixed 2026-11-11: such an approval let a
  second identical push through). The check binds to the pushing session:
  its request records the session the process tree names (a waiting task
  worker waits on it), and only a grant that session's own hook used covers
  the push. A used row's `push-target` notes count only when they match its
  `url` and `ref` destinations and its payload (`prepush::targets_consistent`).
  The installer copies the check to `~/.local/share/nucleus/hooks/
  approvals-pre-push`; the operator chains it from the machine-wide
  pre-push hook. The work pipeline's pushes run with hooks off and never
  reach it.
- **Mail commands**: `sendmail`, `mail`, `mailx`, `msmtp(q)`, `mutt`,
  `neomutt`, `s-nail`, `ssmtp`, `swaks`, and `curl` with an SMTP URL or
  `--mail-rcpt`. Recipients from the arguments, and from the To/Cc/Bcc
  headers of the message (`-t`, or when no argument names one). Payload:
  the bytes of the message (a file named with `<`, or a literal
  heredoc/here-string) and of every argument that names a file. `osascript`
  code that tells a mail app to send is in scope.
- **Files an approved action reads are pinned (review M3).** A send that
  reads files must be one plain command. When its grant is used, the hook
  copies each file into a new private folder under
  `~/.config/nucleus/approved-files/` (0700, files 0400), checks each copy
  against the hash that was approved, and answers `allow` with an
  `updatedInput` whose command reads the copies. A file swapped after the
  check cannot change what is sent. Copies older than a day are removed.
- **Mail connector** (checked against the installed Gmail connector's
  schema, review H7/T2): an MCP server whose name contains `mail`. A send
  (`send…`, `reply…`, `forward…`) needs its recipients in the input; keys
  are matched in any style (`to`, `cc`, `bcc`, `toRecipients`, `send_to`,
  …), and every other address in the input outside its text fields counts
  too. A send with a `draftId` (sent as stored, whatever the input says) and
  a draft-sending tool are refused; a reply-all without an explicit `cc` is
  refused. Drafts themselves are not sends. Bulk: a
  trash/delete/move/label/archive/modify tool whose input carries at least
  `bulk_mail_threshold` message or thread ids. The installed connector's
  trash and label tools take one id per call, so this never fires for it
  (review L5, open).
- **Calendar**: an MCP server or tool whose name contains `calendar`, a tool
  that creates or changes an event. Every address anywhere in its input
  (`attendees`, `attendeeEmails`, `addedAttendees`, `addedAttendeeEmails`,
  quick-add text, a calendar id) except lists of removed attendees, other
  than the operator's own addresses.
- **Form submissions (ADR-040 footnote 3).** Sites are configured
  (`[approvals] form_sites`). A browser call that can submit (a click, a
  drag, Enter, accepting a dialog, page scripts, a fill with `submit`) is in
  scope when the session's current page is on one of them. A page script
  (`evaluate`, `run_code`) is also in scope from any page when it names a
  configured site or its host; one that navigates or sends (`goto`,
  `location`, `fetch`, `XMLHttpRequest`, `sendBeacon`, `window.open`,
  `submit`, `.click(`) from another page is refused (review M1). The page
  comes from the transcript (`Page URL:` in a browser tool's result, or a
  navigation's URL); a URL printed by any other tool never counts; after a
  tab switch or a back navigation the page is unknown, and an unknown page
  in a session that visited a configured site is refused. The field-values
  hash covers every browser call since the page loaded that ran, except
  pure reads (snapshots, screenshots, console and network lists, waits):
  key presses, drags, dialogs, page scripts and `computer` actions count
  (review M2). A refused call and the current call do not.
- **Deletes** come from the delete guard only (below).

### Routing (ADR-040 §4)

- The caller is decided from the process tree (`crate::caller`): the
  operator's interactive session is the **chat** route; bots, reminder
  fires, task workers, pipeline steps and anything else are **background**.
- **Chat answers (review H1).** The operator answers in the session's chat
  with `allow #N` or `deny #N` (strict form). The answer is taken only from
  the `UserPromptSubmit` hook input, which Claude Code produces when a
  prompt is submitted: the prompt hook decides request N in the store
  (`Decision::chat_session`: only a chat request of that session), records
  that an answer came (stopping the WhatsApp escalation) and adds a
  code-written note. The session transcript is never read for answers: the
  session can write that file. A prompt whose process tree names another
  session than its input decides nothing. Any other prompt ends the
  session's pending chat requests (ADR-040 §5). A session that runs the
  hook by hand with a forged input is refused by the PreToolUse hook (it
  names the hook); one that hides the name is stopped by the sandbox's
  `denyRead` on the key and `denyWrite` on the store. A session that types
  `allow #N` into its own pane (`tmux send-keys`) is refused when the
  command is written out; a hidden one is a residual (ADR-040 §7).
- **The terminal (review H2).** `allow`, `rules add`, `seal` and replacing
  the TOTP secret need both no Claude session among the process's
  ancestors and a TOTP code typed on the controlling terminal (`/dev/tty`,
  never an argument: arguments are visible to other processes). The code
  check shares its replay and lockout state with the dashboard. The process
  tree alone does not prove the operator: a session can start a process
  outside its tree (a detached tmux server, a new window of the operator's
  tmux server). Without a TOTP secret these commands refuse; the operator
  answers in the chat, on WhatsApp or on the dashboard. `deny`,
  `rules revoke` and `totp-unlock` only stop things and need the terminal
  only. The first `totp-setup` (no secret yet) is trust on first use: a
  session that runs it first owns the secret, which the operator notices
  because his authenticator has no entry.
- **WhatsApp.** Notices are code-owned `[approvals.texts]` texts queued to
  the target `dm` with the source `work:ask`, so the bot routes the
  operator's next DM message to the ADR-036 interpreter without any change
  on the TypeScript side; a quoted reply to a notice routes the same way,
  and other DM messages reach the DM chat session, whose code-built decision
  block now lists open requests and tells it to run
  `nucleus work interpret-latest`. Operator identity is the bot's existing
  `isOperatorId` check (only rows with `sender = operator` are read).
  The interpreter gets one code-built line per open request (number, agent
  registry name, kind and counts) and answers with a new `request` key and
  `allow`/`deny`; answers without the key stay valid. Code runs an answer
  only for a listed request, bound to its action hash. ADR-036's
  confirmation rules apply: a voice note or a forward, a request not named
  (`#N` or the bare number) while anything else waits (items and requests
  counted together), and a number that is also a waiting item's, get a
  confirmation question first (review M4). Confirmation questions live in work.db (schema v13:
  `item_id` may be NULL, `approval_id` and `action_hash` added).
- The approvals tick (`nucleus approvals tick`, and at the start of every
  `nucleus work tick`, which launchd runs each minute) closes expired
  requests, queues chat requests' WhatsApp notices after
  `chat_whatsapp_after_minutes`, retries notices that failed, and types due
  decision messages. With `[work] enabled = false` the work tick still reads
  DM answers when approvals are on (`pipeline::tick_inbound`).
- **Typed decision messages** start with `[nucleus approvals]` and are typed
  into the session's tmux pane (`TMUX_PANE` and the socket from `TMUX`,
  recorded by the hook; a pane of another tmux server than the default one
  gets nothing, review L2) after the
  ADR-021 idle gate, or queued to the bot's inbox for the WhatsApp DM chat
  session (the turn engine owns that window, ADR-033). Other chat windows
  and sessions outside tmux get none (the operator tells the session).
  Each message is retried by the tick up to 5 times. The message grants
  nothing: the hook decides what runs.
- **Task workers** do not finish a task whose session ends its turn with
  "waiting for approval #N" while that request is open or its decision
  message is due; they fail the step when the request expires or the
  decision cannot be typed. Local and remote workers share this state
  (`tasks::Turns`), and the tool failures of every turn reach the result's
  ADR-044 notes, minus the refused call the session runs again.
- **Task workers on another machine (ADR-047).** A worker a node daemon
  runs has `NUCLEUS_NODE_WORKER` in its session's start environment; for
  such a caller the hook, the pre-push check and the delete guard's request
  record nothing on the node. They send the call itself (never an identity)
  to the daemon's local socket and wait; the daemon resolves it with the
  hook's resolver and sets the session from the process tree; the task's own worker on the control plane reads
  the ask through the signed node channel, checks it belongs to the task's
  session and node, records and decides it in the control plane's store as
  a background request (`Delivery::Task`, column `task:<id>`), and answers
  through the channel, bound to the session and the action hash. The grant
  is used in the control plane's store when the same action is asked again;
  the node holds asks in memory only, and a daemon restart drops them. The
  task's worker types the decision message through the daemon; the tick
  leaves `task:` rows to it and gives them up once the worker is gone.
  Details and residuals: ADR-047 implementation notes, "Approvals of remote
  workers".
- **ADR-046**: open requests are listed in the "what needs you" view and
  its daily message by `needs_you::sources::ApprovalRequests` (`approve or
  deny #N`, link `/approvals?request=N`). The separate
  `GET /approvals/api/needs-you` endpoint of the first build was removed at
  the integration.

### Operator confirmation on the dashboard (ADR-040 §6, footnote 5)

- Covered routes in this build: `POST /approvals/api/decide`,
  `POST /approvals/api/rules/revoke`, `POST /skills/api/suggestions/accept`
  (ADR-038), `POST /agents/api/knowledge/accept` (ADR-042), and the broker
  unlock and live login view input of ADR-045. Every one calls
  `OperatorGate::check`.
- Methods: `[approvals.dashboard] confirmation` lists them: `"totp"`,
  `"passkey"`, `"totp,passkey"` or `"none"`. A configured method that is
  not set up does not count; with no usable method every covered route is
  refused (fails closed). `GET /approvals/api/unlock` reports the usable
  `methods`, whether a passkey can be registered (`passkey_registration`)
  and why a configured method is not usable.
- **TOTP** (`confirmation` contains `totp`). `nucleus approvals totp-setup`
  (terminal only) writes a 20-byte secret, base32, to
  `[approvals.dashboard] totp_secret_file` (default
  `~/.config/nucleus/operator-totp`, refused inside the workspace) with mode
  0600 and prints the `otpauth://` URI. One step of clock drift is accepted.
  The check's state is a file next to the secret (`<secret>.state`), shared
  with the terminal's check and kept across restarts: a code (or an older
  one) is never accepted twice on either path; five wrong codes in five
  minutes start a lockout of five minutes, each next one twice as long, and
  the fourth in a row holds until `nucleus approvals totp-unlock` runs in a
  terminal; every lockout queues a code-built WhatsApp notice (review M6).
  The counter is global: a device that keeps sending wrong codes keeps the
  dashboard locked, and the notice tells the operator.
- **Passkeys** (`confirmation` contains `passkey`; `approvals::passkey`).
  - Relying party: `passkey_origin` and `passkey_rp_id`, empty by default;
    `Settings::load` fills them from `NUCLEUS_PUBLIC_URL` (the origin is its
    scheme, host and port; the id is the host) before the seal overlay, so
    `nucleus approvals seal` records the resolved values and a session that
    later edits `.env` does not move the relying party. The origin must be
    `https` (or `http://localhost`); the id must be the origin's host or a
    parent domain of it with a dot. The three passkey fields are left out of
    the sealed text while empty, so a seal written before this build still
    verifies; it then has no relying party, and passkeys are refused until
    the operator seals again.
  - Store: `passkey_file` (default `~/.config/nucleus/operator-passkeys`),
    JSON, mode 0600, read only when it is a regular file its owner alone can
    read, changed under an exclusive `flock` on `<file>.lock` and replaced
    through `<file>.tmp`. It holds the operator's random user handle, each
    passkey's id, public key, counter, label, relying-party id and times,
    and the open enrollment (only the SHA-256 of its code). The hook refuses
    reads and writes of the file and both sidecars, by path and by the name
    `operator-passkeys` (`seal::Protected`); the name is refused also in a
    read-only command such as `cat`, at any path (`READ_BY_NAME` in
    `hook.rs`, with the approvals key, the TOTP secret and the settings
    seal). At most 10 passkeys.
  - No trust on first use (review H1, fail closed). Passkeys need a TOTP
    secret: without one, `passkey-enroll` and `passkey-remove` refuse and
    say to run `nucleus approvals totp-setup` first, and the dashboard
    neither offers registration nor accepts a passkey (`passkey::
    totp_secret_ready`, `NEEDS_TOTP`). The TOTP secret is what proves the
    operator to a terminal process: ADR-040 §7 records that a session can
    start a process outside its tree (a new tmux server), which the process
    tree then reports as a terminal. A passkey-only setup is bootstrapped
    through `totp-setup` (the secret then only guards enrollment and
    removal; `confirmation` may still be `"passkey"`).
  - Registration needs an enrollment code. `nucleus approvals
    passkey-enroll` runs only in a terminal (no Claude session above it),
    with a TOTP code typed on `/dev/tty`. Before the code is printed it
    queues a code-owned WhatsApp notice (`passkey::ENROLL_OPENED_TEXT`); a
    notice that cannot be queued stops the enrollment (fail closed). When
    the settings are sealed and the seal has no passkey origin, it refuses
    with the reseal instruction instead of printing a code the dashboard
    would refuse (review L8). The approvals hook also refuses
    `nucleus approvals passkey-enroll|passkey-remove` from sessions, wrapped
    (`tmux new-session '…'`, `sh -c '…'`) or not; the TOTP code is the real
    check. The
    code (80 random bits, printed as `XXXX-XXXX-XXXX-XXXX`) is single use,
    lives 10 minutes, and five wrong codes cancel it, at the options route
    and at the register route alike (a wrong code is written even though
    the registration fails, review L2); a cancellation queues a code-owned
    WhatsApp notice (`passkey::ENROLL_CANCELLED_TEXT`, review M2). On the approvals page
    the operator enters it under "register a passkey": `POST
    /approvals/api/passkey/register/options` checks the code (a wrong one
    counts) and returns the creation options (ES256 and EdDSA, user
    verification required, resident key preferred, attestation `none`,
    the registered passkeys excluded); the browser runs
    `navigator.credentials.create`; `POST /approvals/api/passkey/register`
    checks the client data (`webauthn.create`, the issued challenge, the
    configured origin, not cross-origin), the authenticator data (the
    relying-party id hash, user present, user verified, an attested
    credential whose id matches, a P-256 key that is a point on the curve,
    checked with ring's ECDH, review L5) and the code again, uses the code up and
    stores the key. Attestation is not checked: what is trusted is the
    terminal's code, not the authenticator's maker. Registering does not
    unlock the browser. Every registration queues a code-owned WhatsApp
    notice (`PASSKEY_REGISTERED_TEXT`).
  - Confirmation: `POST /approvals/api/passkey/options` returns the request
    options (a new challenge, the relying-party id, the registered
    passkeys, user verification required); the browser runs
    `navigator.credentials.get`; `POST /approvals/api/passkey/unlock`
    checks the client data (`webauthn.get`, challenge, origin, not
    cross-origin), the relying-party id hash, user presence and
    verification, the user handle when one is sent, the signature over
    `authenticatorData ‖ SHA-256(clientDataJSON)` with the stored key
    (ring: ECDSA P-256 SHA-256, Ed25519), and the counter, then issues the
    same cookie as a TOTP code.
  - Counter: when the stored or the received counter is not zero, the
    received one must be greater. A counter that did not grow refuses the
    confirmation, leaves the stored counter as it was and queues a
    code-owned WhatsApp notice (`PASSKEY_COUNTER_TEXT`). Synced passkeys
    that always report 0 keep working.
  - Challenges (review M1, L1): stateless, so no visitor can fill a pool
    and evict the operator's. A challenge is `nonce(16) ‖ issued(8) ‖
    ceremony(1) ‖ HMAC-SHA256(key, nonce ‖ issued ‖ ceremony ‖ binding)`;
    the key is random per dashboard process (a restart ends every
    ceremony). The binding is the browser's ceremony cookie
    `nucleus_passkey_ceremony` (32 hex characters, `HttpOnly`,
    `SameSite=Strict`, `Path=/approvals/api/passkey`, 10 minutes, `Secure`
    with `secure_cookie`), set by the options routes when the browser has
    none. The unlock and register routes refuse a request without that
    cookie, and a challenge is accepted only with the cookie it was issued
    to, for its ceremony, within 5 minutes. A challenge is marked used only
    after its ceremony verified (the signature for a confirmation, the
    enrollment code for a registration), so the used set (at most 4096,
    each entry kept 5 minutes) grows only with real ceremonies; past that
    cap ceremonies are refused, not evicted (fail closed). An assertion
    relayed from another browser is refused, so the cookie goes to the
    browser that asked.
  - Origins that browsers refuse are refused at configuration with the
    reason (review L4): an IP address (the last label numeric), port 0, and
    the default port written out (`:443` for https, `:80` for http).
  - Store files (review L3): reads open the file with `O_NOFOLLOW` and
    check the open descriptor (regular file, owner-only mode), so a symlink
    is refused and nothing can swap the file between check and read; a
    write removes `<file>.tmp` first and creates it new (`O_EXCL`,
    `O_NOFOLLOW`, mode 0600), so a planted symlink or a stale
    world-readable temporary file never receives the store.
  - CBOR: arguments must be in their shortest form (canonical CBOR, review
    L6); map key order is not checked.
  - The software authenticator (`passkey::soft`) is built only for tests:
    `cfg(test)` in core, the `test-soft` feature for the dashboard's
    dev-dependency (review L7).
  - `nucleus approvals passkey-list` lists the passkeys;
    `passkey-remove <id prefix or label>` removes one: terminal and a TOTP
    code like `passkey-enroll`, because removing the last passkey must not
    reopen anything, and a code-owned WhatsApp notice
    (`passkey::PASSKEY_REMOVED_TEXT`) is queued before the removal (fail
    closed when it cannot be).
  - The page (`OperatorConfirm`, `web/src/lib/passkey.ts`) converts the
    base64url options to buffers and back; it shows "use passkey" only where
    the browser supports WebAuthn.
- Reading: the needs-you lines and the counts are open on the tailnet; the
  list and a request's detail hide the resolved action (recipients,
  command, files, manifest, working folder, session) unless the browser is
  unlocked (review M7). `POST /lock` refuses cross-site requests (L1).
- The unlock is a random 32-byte token kept in the dashboard's memory with
  its expiry (`unlock_minutes`, default 15), sent as the cookie
  `nucleus_operator_unlock` with `HttpOnly; SameSite=Strict; Path=/` (and
  `Secure` with `secure_cookie = true`), whichever method confirmed.
  Cross-site requests are refused before the cookie or a request body is
  read. A dashboard restart drops every unlock.
- Tests: `approvals::passkey::tests` (a software authenticator,
  `passkey::soft`, with real ES256 and Ed25519 keys: registration and
  assertion, each check of both ceremonies refusing, the counter rules,
  challenge reuse, ceremony mix-up, expiry, another process's key, a
  flood that evicts nothing, the browser binding, a wrong code at the
  register route counted, an off-curve key, symlinked store files, IP and
  default-port origins, enrollment preconditions (TOTP secret, sealed
  origin), enrollment expiry and cancellation, the relying party from the config or the public URL,
  the store's mode check and removal), `approvals::passkey::cbor::tests`,
  `approvals::seal::tests::the_passkey_relying_party_is_sealed_and_an_older_seal_still_verifies`
  and `protected_paths_cover_the_store_secrets_and_settings`, and the
  dashboard routes in `handlers::approvals::tests` (a passkey unlocks like
  a code and TOTP stays; a passkey alone; registration needs the code, the
  configured origin and the same site; the WhatsApp notices; passkeys
  refused without a TOTP secret; an options flood that does not stop the
  operator's passkey and the ceremony cookie; an enrollment cancelled by
  wrong codes reported), `approvals::hook::tests` (passkey enrollment and
  removal refused to sessions, also wrapped), and
  `web/src/lib/passkey.test.ts` for the page's conversions.

## The delete guard integration point (ADR-041 §1.5)

The delete guard is a separate hook binary (`tools/hooks/delete-guard`)
that does not link the store. Its `approval::operator_approval` runs the
program named in the `[approvals]` table of `delete-guard.toml` (`program`,
by default the installed `nucleus-approvals`; `workspace`, the Nucleus
checkout) as below, within 10 seconds and the guard's own time limit. A
missing table, a program that fails, times out or answers anything else
grants nothing. Tested end to end with the real binaries in
`nucleus/tests/delete_approval_it.rs`. The call:

```sh
nucleus approvals request --kind delete <<'EOF'
{"command": "<the command without the guard's token comment>",
 "cwd": "<the session's working folder>",
 "session_id": "<hook input session_id>",
 "manifest": ["<dry-run line>", "…"],
 "request": null,
 "reasons": ["<why it needs the operator>", "…"]}
EOF
```

and reads one JSON line:

```json
{"outcome": "granted" | "pending" | "refused", "request": <number or null>, "message": "<text for the session>"}
```

- `granted`: run the command (the grant is used now, once).
- `pending`: refuse the command with `message` (it ends with "waiting for
  approval #N"); the request is recorded and routed (chat or background, by
  the caller's process tree, which the guard's child process inherits).
- `refused`: refuse with `message` (the operator denied this exact action a
  short while ago, or approvals are disabled).
- Any failure to run or parse: the guard refuses (fails closed).

In Rust the same entry point is
`nucleus_core::approvals::request_delete(workspace_root, cfg, &DeleteRequest, &CallerContext)
→ Outcome::{Granted, Pending, Refused}`. The store computes the action hash
over `{kind: delete, tool: Bash, input: {command}, cwd, session_id, agent,
notes: reasons}` and the manifest hash over the sorted lines, so a grant is
used only when the command, the working folder, the session and the dry-run
list all match (ADR-040 §2 "One request record").

## Reminder commands (ADR-041 fix round M7)

A seventh kind, `reminder_command`, holds a condition or fallback command a
session sets on a reminder. The reminders CLI files it in process
(`reminders::commands::set` → `hook::submit_local`); no tool call is held,
the reminder is stored at once and only its command waits. The identity is
`approvals::ReminderCommand::identity` (reminder id, kind and command as
the tool input). `what` names the reminder and the kind, never the command;
the WhatsApp notice adds the fenced command after its line
(`route::reminder_command_block`). A grant is carried out by Nucleus: the
next reminders tick lists usable grants of the kind
(`store::usable_grants`), uses each once (`store::use_grant`, bound to its
action hash) and records the command in `memory/reminder-commands.db`. The
decision message for this kind tells the session to run nothing. The
identity also lists the files the command runs with their SHA-256
(`approvals::command_files`), and every text that shows the command writes
control and format characters as `\u{XXXX}` escapes (review round 2 N3).
`memory/reminder-commands.db` is protected like `approvals.db`: the hook
refuses writes to it by path and by name (also with approvals off, together
with reads of the key), and each record carries a MAC under the approvals
key bound to the authorization epoch (review round 2 N1). Details:
`docs/ADR-041-implementation-notes.md`, "Reminder commands".

## Install (not done by this build)

Nothing was installed on any machine. To enable:

1. Build the binary (`tools/build.sh`), so
   `<workspace>/target/release/nucleus` has the `approvals` command.
2. `tools/hooks/install-approvals-hook.sh` copies the wrapper, the binary
   (`nucleus-approvals`) and the pre-push check to
   `~/.local/share/nucleus/hooks`, and adds the PreToolUse entry (matcher
   `*`, fails closed) and the UserPromptSubmit entry (fails open) to
   `~/.claude/settings.json`, idempotently. Run it again after every build
   to update the binary the hook runs. Test it first in a `nucleus-test-*`
   bot session (global hooks run in bot sessions too).
3. Chain the pre-push check from the machine-wide pre-push hook (the global
   `core.hooksPath` folder), before the repository's own: the installer
   prints the line.
4. Optional: `[approvals] form_sites` in `nucleus.toml`;
   `NUCLEUS_OPERATOR_EMAILS` in `.env`.
5. `nucleus approvals totp-setup` in a terminal (the terminal's `allow` and
   `rules add` need it; the dashboard buttons need it with
   `[approvals.dashboard] confirmation = "totp"` and a dashboard restart).
   For passkeys: `confirmation = "totp,passkey"` (or `"passkey"`), the
   dashboard served over HTTPS at `NUCLEUS_PUBLIC_URL` (or
   `passkey_origin`), seal, restart the dashboard, then
   `nucleus approvals passkey-enroll` and "register a passkey" on the
   approvals page.
6. `nucleus approvals seal` in a terminal, after every change of the
   approval settings.
7. When the ADR-041 sandbox is turned on (ADR-041 §3), add the `denyRead`/`denyWrite`
   entries of "Protected paths and the sandbox", and the paths to the
   delete guard's `protected` list.

## What fails closed, and what is open

- **Passkeys (WebAuthn): built** (above). Not tested against a real
  browser and authenticator here: the verifier is tested with a software
  authenticator and the page's conversions with a fake
  `navigator.credentials`. RS256 keys (some Windows Hello authenticators)
  are refused: only ES256 and EdDSA. A passkey whose relying party is a
  parent domain needs `passkey_rp_id` set by hand.
- **Without a usable method** (no TOTP secret, no registered passkey, no
  valid relying party), Allow/Deny and suggestion accept are refused on the
  dashboard (WhatsApp, the session chat and the terminal still work).
- **Same-user residuals.** Listed in ADR-040 §7: a session that reads the
  key or the TOTP secret, a program that writes a protected file without
  naming it, a valid row or epoch marker written back, a hidden typed
  answer, browser state taken from the transcript, and the ADR-036 rows.
  Each is closed by the ADR-041 sandbox entries above.
- **Not recognised:** a compiled program or a script the hook cannot read
  that sends mail itself, `curl` to an HTTP mail API, a bulk move made of
  many single-message calls (L5), a form submitted by a browser that is not
  an MCP browser tool. git pushes of every spelling reach the pre-push
  check, unless a program turns git's hooks off. The sandbox (ADR-041 §2)
  and network policy are the layers for those.
- **Not done from the review:** L5 (a rolling count of single-message mail
  moves), L6 (a ceiling on chat requests once they reach WhatsApp), L7 (a
  test of a task worker whose runtime limit is shorter than the request's
  expiry), L3 (`epoch bump` still runs from a detached process, for the
  restore job; denial of service only), L4 (ADR-036 confirmations created
  before the first epoch marker are closed once at the first deploy).
- **Saved rules** bind to an automation identity, not to an agent label
  (review M5): the reminder worker starts each fire's session with
  `NUCLEUS_AUTOMATION=reminder:<id>` in its start environment, read from
  the process tree like `NUCLEUS_AGENT`. A rule allows form submissions of
  that one reminder on one site; another fire (a reminder an injected
  session scheduled) and the operator's interactive sessions still ask. A
  request without an automation cannot become a rule. Rules are made from
  the dashboard, with `nucleus approvals allow N --save-rule`, or
  `nucleus approvals rules add reminder:<id> SITE`; not from WhatsApp.
- **ADR-046's view and daily message** list open requests (built and
  connected at the integration, 2026-11-11).
- **ADR-043's restore** starts the new epoch through the shared marker
  (above). `nucleus rollback` with snapshots asks for the operator's
  approval as a delete request whose manifest names every database it may
  restore or move aside (`generations::restore_request`); the grant is used
  by the next `nucleus rollback`, once.
- **Footnotes 1 and 2** (contacts, ntfy buttons) are not built.
- **Remote task workers (ADR-047)**: built 2026-11-11 (above; the open
  item "remote workers lack the approval wait and cross-turn failures" is
  closed). Open: nothing checks that the hook is installed for the node
  daemon's user, and the same-user socket residual waits for the ADR-041
  sandbox (`denyWrite` on `memory/node/`).
- **The real-session test** of ADR-040's verification list (a
  `nucleus-test-*` tmux session that is refused, ends its turn, receives the
  typed approval, runs once and is refused on a repeat) was not run in this
  build; the hook, store, routing and interpreter paths are covered by unit
  and integration tests with temporary workspaces.
- ADR-003's denylist entry `Bash(rm:*)` is unchanged (ADR-041 footnote 1).
