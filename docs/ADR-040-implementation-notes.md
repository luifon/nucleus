# ADR-040 implementation notes

Date: 2026-11-11
Relates to: [ADR-040](ADR-040-operator-approvals.md), [ADR-041](ADR-041-delete-guard-and-write-sandbox.md),
[ADR-043](ADR-043-update-generations-and-rollback.md), [ADR-046](ADR-046-what-needs-you.md),
[ADR-036](ADR-036-work-items-and-issue-pipeline.md), [ADR-033](ADR-033-turn-engine-and-task-ledger.md),
[ADR-015](ADR-015-nucleus-dashboard-unified-operator-app.md)

This file records what the first build of ADR-040 decided where the ADR left
a choice open, how the parts fit, and what is not done yet. The ADR remains
the authority on behaviour.

## Parts

| Part | Where |
|---|---|
| Request store (`memory/approvals.db`) | `core/src/approvals/store.rs` |
| Resolved action and hashes | `core/src/approvals/identity.rs` |
| Authorization epoch marker | `core/src/approvals/epoch.rs` |
| Recognising and resolving actions | `core/src/approvals/resolve.rs`, `core/src/approvals/shell.rs` |
| Hook logic (PreToolUse, UserPromptSubmit) | `core/src/approvals/hook.rs` |
| WhatsApp notices, typed decision messages, tick, ADR-046 lines | `core/src/approvals/route.rs` |
| TOTP (RFC 6238) | `core/src/approvals/totp.rs` |
| CLI `nucleus approvals …` | `core/src/cmd/approvals.rs` |
| WhatsApp answers through the ADR-036 interpreter | `core/src/work/decide.rs`, `core/src/work/pipeline.rs`, `core/src/work/store.rs` (v13) |
| Task workers waiting for an answer | `core/src/tasks.rs` (`follow`) |
| Hook wrapper and installer | `tools/hooks/approvals-hook.sh`, `tools/hooks/install-approvals-hook.sh` |
| Dashboard API and operator confirmation | `nucleus-dashboard/api/src/handlers/approvals.rs`, `operator_gate.rs` |
| Dashboard page | `nucleus-dashboard/web/src/pages/ApprovalsPage.tsx` |
| Settings | `[approvals]`, `[approvals.dashboard]`, `[approvals.texts]` in `nucleus.toml`; `NUCLEUS_OPERATOR_EMAILS` in `.env` |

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

No epoch marker existed on main. It is defined here: the plain file
`memory/authorization-epoch` with one line `<64 hex random> <RFC 3339 start>`.
It is not a database, so ADR-043's snapshots never contain it. Every request
records the epoch it was created in; a grant from another epoch is never
used and a pending request from another epoch is closed as `revoked` (its
session gets a typed note). ADR-036 confirmations created before the epoch
started are closed by the work pipeline at the next operator message.

`nucleus approvals epoch bump` (or `approvals::epoch::bump` in process)
starts a new epoch with a fresh random token. **ADR-043's restore must call
it after restoring any database snapshot and before queued work resumes.**
Because the token is random, a bump never yields an earlier value, even when
the marker file itself came back from a backup. A missing marker is created
on first use; a damaged one fails closed (every check errors until bumped).

### Recognising the actions

- **Bash** commands are parsed with brush-parser 0.4, the bash grammar
  parser the delete guard uses (`shell.rs`). Every simple command is found
  in lists, pipelines, subshells, groups, loops, conditionals, function
  bodies, command and process substitutions; literal `eval` and
  `sh|bash|zsh|dash -c` code is parsed the same way, nested. Arguments are
  resolved only when they are known before the command runs. A command in
  scope with an unresolved argument, a non-literal `eval`/`-c`, or input
  from a pipe is refused with the rewrite request.
- **git push**: `git [global options] push …`, `git -C`, `cd X && git push`,
  `git -c alias.x=push x` and aliases from the repository's config. The
  resolved action adds the remote name and push URL, each refspec, and the
  commit each source ref names (and the whole ref list for `--all`,
  `--mirror`, `--tags`). A new commit therefore changes the hash with the
  command unchanged. Git is run read-only with `core.fsmonitor` emptied.
  The work pipeline pushes in Nucleus code, never through a session's Bash,
  so it is outside the hook by construction.
- **Mail commands**: `sendmail`, `mail`, `mailx`, `msmtp(q)`, `mutt`,
  `neomutt`, `s-nail`, `ssmtp`, `swaks`. Recipients from the arguments, and
  from the To/Cc/Bcc headers of the message (`-t`, or when no argument names
  one). Payload: the bytes of the message (a file named with `<`, or a
  literal heredoc/here-string) and of every argument that names a file
  (attachments, `@file`). `osascript` code that tells a mail app to send is
  in scope; its script text (or file) is the payload and its addresses the
  destinations.
- **Mail connector**: an MCP server whose name contains `mail`. A tool whose
  name sends (`send…`, `reply…`, `forward…`, `send_draft`) needs explicit
  recipients (`to`/`cc`/`bcc` in the input); a reply or a saved draft without
  them is refused with the rewrite request, because the recipients are not
  readable before the call. Bulk: a trash/delete/move/label/archive/modify
  tool whose input carries at least `bulk_mail_threshold` message or thread
  ids (label and folder ids are not counted).
- **Calendar**: an MCP server or tool whose name contains `calendar`, a tool
  that creates or changes an event, with an attendee (or a quick-add address)
  other than the operator's own addresses (`NUCLEUS_PERSONAL_EMAIL`,
  `NUCLEUS_GMAIL_ACCOUNT`, `NUCLEUS_OPERATOR_EMAILS`). The reminder
  `calendar` channel invites only the operator and passes.
- **Form submissions (ADR-040 footnote 3).** Sites are configured
  (`[approvals] form_sites`, origins, in the untracked `nucleus.toml`). A
  browser tool call that can submit (a click, Enter, page scripts, a fill
  with `submit`) is in scope when the session's current page is on one of
  them. The page comes from the session transcript: the newest page URL a
  browser tool reported (`Page URL:` in a browser tool's result, or a
  navigation's URL). A URL printed by any other tool never counts. After a
  tab switch or a back navigation the page is unknown; an unknown page in a
  session that has visited a configured site is refused ("take a page
  snapshot first"). The field-values hash covers every field-setting browser
  call since the page was loaded, in order. The tool input includes the
  element reference, so a call made against a new snapshot can be a new
  request after an approval (fails closed, may ask twice).
- **Deletes** come from the delete guard only (below).

### Routing (ADR-040 §4)

- The caller is decided from the process tree (`crate::caller`): the
  operator's interactive session is the **chat** route; bots, reminder
  fires, task workers, pipeline steps and anything else are **background**.
- **Chat answers.** The operator answers in the session's chat with
  `allow #N` or `deny #N` (strict form). The answer counts only as an
  operator prompt recorded in the session transcript (not a tool result, a
  meta record, an agent message or a Nucleus-typed message), read by the
  PreToolUse hook at the session's next attempt: the first operator prompt
  after the request decides it. An `allow` older than `grant_minutes` ends
  the request instead. Any other prompt ends the request (ADR-040 §5). The
  UserPromptSubmit hook only ends requests at once, records that an answer
  came (stopping the WhatsApp escalation), applies a `deny` at once (a
  denial can only stop an action), and adds a code-written note; it never
  grants. The CLI `allow`/`deny` run only from a terminal with no Claude
  session among its ancestors, so a session cannot approve its own request.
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
  confirmation rules apply: a voice note or a forward, and a request not
  named (`#N` or the bare number) while several wait, get a confirmation
  question first. Confirmation questions live in work.db (schema v13:
  `item_id` may be NULL, `approval_id` and `action_hash` added).
- The approvals tick (`nucleus approvals tick`, and at the start of every
  `nucleus work tick`, which launchd runs each minute) closes expired
  requests, queues chat requests' WhatsApp notices after
  `chat_whatsapp_after_minutes`, retries notices that failed, and types due
  decision messages. With `[work] enabled = false` the work tick still reads
  DM answers when approvals are on (`pipeline::tick_inbound`).
- **Typed decision messages** start with `[nucleus approvals]` and are typed
  into the session's tmux pane (`TMUX_PANE` recorded by the hook) after the
  ADR-021 idle gate, or queued to the bot's inbox for the WhatsApp DM chat
  session (the turn engine owns that window, ADR-033). Other chat windows
  and sessions outside tmux get none (the operator tells the session).
  Each message is retried by the tick up to 5 times. The message grants
  nothing: the hook decides what runs.
- **Task workers** do not finish a task whose session ends its turn with
  "waiting for approval #N" while that request is open or its decision
  message is due; they fail the step when the request expires or the
  decision cannot be typed.
- **ADR-046**: `route::needs_you` builds one code-written line per open
  request (`approve or deny #N`, link `/approvals?request=N`), served at
  `GET /approvals/api/needs-you`. The ADR-046 view itself is not built.

### Operator confirmation on the dashboard (ADR-040 §6, footnote 5)

- Covered routes in this build: `POST /approvals/api/decide`,
  `POST /approvals/api/rules/revoke`, and `POST /skills/api/suggestions/accept`
  (ADR-038). The broker unlock and live login view of ADR-045 and ADR-046's
  actions do not exist yet; they must call the same `OperatorGate::check`.
- Method: **TOTP** (`confirmation = "totp"`). `nucleus approvals totp-setup`
  (terminal only) writes a 20-byte secret, base32, to
  `[approvals.dashboard] totp_secret_file` (default
  `~/.config/nucleus/operator-totp`, refused inside the workspace) with mode
  0600 and prints the `otpauth://` URI. One step of clock drift is accepted;
  a code (or an older one) is never accepted twice; five wrong codes in five
  minutes lock the unlock route for five minutes.
- The unlock is a random 32-byte token kept in the dashboard's memory with
  its expiry (`unlock_minutes`, default 15), sent as the cookie
  `nucleus_operator_unlock` with `HttpOnly; SameSite=Strict; Path=/` (and
  `Secure` with `secure_cookie = true`). Cross-site requests are refused
  before the cookie is read. A dashboard restart drops every unlock.
- With `confirmation = "none"` (the default) or a secret that is missing or
  readable by others, every covered route is refused: fails closed.

## The delete guard integration point (ADR-041 §1.5)

The delete guard is a separate hook binary (`tools/hooks/delete-guard`,
branch of its own) whose `approval::operator_approval` grants nothing until
ADR-040 exists. Its replacement calls:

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

## Install (not done by this build)

Nothing was installed on any machine. To enable:

1. Build the binary (`tools/build.sh`), so
   `<workspace>/target/release/nucleus` has the `approvals` command.
2. `tools/hooks/install-approvals-hook.sh` adds the PreToolUse entry
   (matcher `Bash|mcp__.*`, fails closed) and the UserPromptSubmit entry
   (fails open) to `~/.claude/settings.json`, idempotently. Test it first in
   a `nucleus-test-*` bot session (global hooks run in bot sessions too).
3. Optional: `[approvals] form_sites` in `nucleus.toml`;
   `NUCLEUS_OPERATOR_EMAILS` in `.env`.
4. For the dashboard buttons: `nucleus approvals totp-setup` in a terminal,
   then `[approvals.dashboard] confirmation = "totp"` and a dashboard restart.

## What fails closed, and what is open

- **Passkeys (WebAuthn): not built.** A passkey needs a relying-party id,
  which is the dashboard's public origin (`NUCLEUS_PUBLIC_URL` host versus
  the tailnet name), and that is not decided. `confirmation = "passkey"`
  refuses every covered route.
- **Without TOTP set up**, Allow/Deny and suggestion accept are refused on
  the dashboard (WhatsApp, the session chat and the terminal still work).
- **The TOTP secret and same-user processes.** The secret file is outside
  the workspace with mode 0600, but sessions run as the same OS user and can
  read it until the ADR-041 write sandbox (or a read deny for that path) is
  on. A session that reads it can compute codes; the cookie it would get is
  still bound to the dashboard's own memory and expires. Until the sandbox
  denies reads of the file, treat TOTP as protection against other tailnet
  devices, not against a hostile local session. Moving the secret behind the
  ADR-028 secret store or the macOS Keychain is open.
- **Transcript tampering.** A chat answer is read from the session
  transcript. A process of the same user can append a forged operator
  prompt to that file; ADR-033 already records that these checks are not
  isolation. A raw `tmux send-keys` of `allow #N` into an interactive pane
  would also be read as the operator's (session-send always wraps its
  messages in the agent envelope, which never counts).
- **Not recognised:** a program that sends mail itself (a Python `smtplib`
  script, `curl` to a mail API), a bulk move made of many single-message
  calls, a form submitted by a browser that is not an MCP browser tool. The
  sandbox (ADR-041 §2) and network policy are the layers for those.
- **Saved rules** are made from the dashboard ("always allow … on this
  site"), with `nucleus approvals allow N --save-rule`, or
  `nucleus approvals rules add AGENT SITE`; not from WhatsApp.
- **ADR-046's view and daily message** are not built; the request lines and
  the endpoint exist.
- **ADR-043's restore** does not exist yet; it must call
  `nucleus approvals epoch bump`.
- **Footnotes 1 and 2** (contacts, ntfy buttons) are not built.
- **The real-session test** of ADR-040's verification list (a
  `nucleus-test-*` tmux session that is refused, ends its turn, receives the
  typed approval, runs once and is refused on a repeat) was not run in this
  build; the hook, store, routing and interpreter paths are covered by unit
  and integration tests with temporary workspaces.
- ADR-003's denylist entry `Bash(rm:*)` is unchanged (ADR-041 footnote 1).
