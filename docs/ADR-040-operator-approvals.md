# ADR-040 — "Ask me first" approvals

On 2026-12-03 the operator chose tailnet membership as the default protection
for dashboard reads (ADR-015). The tailnet is the trusted perimeter. The
operator treats a tailnet breach as a broader incident.
`[approvals.dashboard] reads = "open"` is the default.
`reads = "device"` keeps the 2026-11-20 private-read device policy.
Dashboard actions still require a fresh operator confirmation in either
mode. If no authenticator is available, the dashboard refuses the action and
points to WhatsApp for approval decisions.


Date: 2026-11-11
Status: accepted; implemented 2026-11-12, not installed (the operator runs
`tools/hooks/install-approvals-hook.sh` on each machine). Not built:
footnotes 1 and 2. What was built and the decisions of the review rounds
are in [ADR-040-implementation-notes.md](ADR-040-implementation-notes.md).

**Relates to:**
- [ADR-003](ADR-003-permissions.md) — amended. ADR-003 has two levels for
  a tool call: allowed (auto mode and its classifier) and denied (the
  `--disallowedTools` denylist). This ADR adds a third level between them:
  the call is held until the operator approves it.
- [ADR-036](ADR-036-work-items-and-issue-pipeline.md) — reused. Approval
  answers on WhatsApp are read by the ADR-036 interpreter
  (`SessionProfile::one_shot_no_tools`, code-built list of pending
  decisions, JSON validated by code) and follow its confirmation rules.
  The work pipeline's own `git push` stays outside this ADR.
- [ADR-033](ADR-033-turn-engine-and-task-ledger.md) — the operator's DM
  path, the `outbound_queue`, the target policy and the secret filter carry
  every approval message; background tasks are one of the sources of
  requests.
- [ADR-021](ADR-021-agent-session-messaging.md) — the message Nucleus
  types into a waiting session after an approval is a code-written typed
  prompt.
- [ADR-015](ADR-015-nucleus-dashboard-unified-operator-app.md) — amended
  for the operator-mutation routes only. ADR-015 authenticates the operator
  routes by tailnet membership alone. The routes that approve, accept or
  unlock (the Allow and Deny buttons of this ADR, suggestion accept of
  ADR-038 and ADR-042, the broker unlock and the live login view of
  ADR-045, and the actions reached from ADR-046's view) also require a
  fresh operator confirmation (§6). The rest of the dashboard keeps
  ADR-015's tailnet-only model.
- [ADR-020](ADR-020-architecture-hardening.md) — the request store has one
  writer and one transaction per state change.
- [ADR-037](ADR-037-ntfy-push-channel.md) — a push with Allow and Deny
  buttons is a possible later channel (footnote 2).
- ADR-041 (delete guard and write sandbox) — uses the same request record,
  which holds the action hash and the delete's dry-run manifest; its
  escalations are approval requests.
- ADR-046 ("what needs you") — lists every open request.

## Context

Every always-on assistant product surveyed in 2026-11 has a level between
"allowed" and "denied": an automatic review of risky actions, approval
answers in chat, or a guard that holds an action until the user answers.
Nucleus has auto mode plus a denylist (ADR-003). A tool call is either run
or refused; nothing waits for the operator.

Rule 6 of the repository's `CLAUDE.md` (outbound messages to shared
audiences need the operator's explicit authorization) is written policy.
No code enforces it. The same holds for the operator's rule that a
`git push` happens only after he has reviewed the change.

## Decision

### 1. Scope

Only actions that Nucleus has built, or that the operator uses, need an
approval:

- Sending email, through the mail connector or the local mail app.
- Deleting or moving many mail messages at once.
- Creating a calendar event that invites anyone other than the operator.
- Browser form submissions on external sites, for example a government
  portal.
- `git push` outside the work pipeline (ADR-036). The work pipeline's
  pushes are Nucleus code and keep their own checks.
- Deleting files outside the session's own working folder. ADR-041 decides
  when a delete needs the operator; when it does, it creates a request of
  this ADR.
- A condition or fallback command that a Claude session sets on a reminder
  (ADR-041 §4): the reminder is stored and its command waits for a request
  of this ADR (kind `reminder_command`); Nucleus records the command when
  the operator approves.

Out of scope: posting to social media, GitHub comments outside the work
pipeline, and payments. Nucleus does not do these and will not.

WhatsApp messages are out of scope as well. The target policy
(`messaging/whatsapp/src/target_policy.ts`) and the allowed IDs
(`WHATSAPP_ALLOWED_DM_JIDS`, the configured groups) already decide whom the
bot can reach. See footnote 1 for the planned contacts feature.

### 2. Mechanism

1. A `PreToolUse` hook recognises an action in the scope above and
   resolves it (see "The approved object" below). It refuses the tool call
   and records a request: a request number, the session that made it, the
   agent, the resolved action in readable form, and the **action hash**: a
   hash of the resolved action.
2. The hook's refusal text tells the session to end its turn with
   "waiting for approval #N". The session does not retry on its own.
3. When the operator approves, Nucleus types a code-written message into
   that session (a typed prompt, ADR-021 and ADR-033). The hook then lets
   that exact action pass once, within 10 minutes of the approval
   (`[approvals] grant_minutes`). At that
   attempt the hook resolves the action again and computes its action hash
   again; it allows the call only when the new hash equals the approved
   one. An action whose hash differs is a new request.
4. The request record and the check are shared with the delete guard
   (ADR-041); see "One request record" below.

A denial is also typed into the session as a code-written message, so the
session can stop or choose another path.

**The approved object.** The operator approves the resolved action, not
only the text of the command or the tool input. The action hash covers:

- the tool name and its full input (the full command for Bash);
- every destination: the recipients of an email (to, cc, bcc), the
  invitees of a calendar event, the remote and ref of a push, the folder
  or label of a bulk mail move;
- a hash of the material payload: the body, the bytes of every attachment,
  and the contents of every file the command reads to build the action
  (for example a file that holds the email body or the recipient list);
- the execution context: the working folder, the session and the agent;
- for a browser form submission: the origin of the page and a hash of the
  field values that the submission sends.

A file-backed or script-backed action whose payload the hook cannot
resolve (a script that builds the message itself, a command whose
recipients or body come from a source the hook cannot read before the call)
is refused with a request to rewrite it in a form the hook can resolve:
the destinations and the payload as arguments or as files named in the
command.

**One request record.** ADR-040 and ADR-041 use one request record. It
holds the action hash and, for a delete, the dry-run manifest of ADR-041
(the list of what would be deleted) with its **manifest hash**. A grant
for a delete is used only when both match at execution: the command
resolves to the approved action hash, and the dry run computed again
gives the approved manifest hash. A request for an action that is not a
delete has no manifest.

What each attempt carries:

- the first attempt carries nothing; the hook records the request, or for
  a delete under ADR-041's threshold returns the manifest and a token;
- a second attempt of a delete under ADR-041's threshold carries that token
  (ADR-041 §1.4);
- an attempt after an approval carries nothing new: the session sends the
  same call again, and the hook computes the action hash and, for a
  delete, the manifest hash, and looks for a grant with those hashes.

### 3. Saved rules

An approval can be saved as a rule for one automation and one site
("always allow here"). The automation is the identity Nucleus gives a
reminder fire (`NUCLEUS_AUTOMATION=reminder:<id>`, read from the process
tree), not a label the session chooses. The job-application automation
gets saved rules for its application sites, so it keeps running without a
request per form. Any other session that submits a form on those sites
still asks. A saved rule never applies to a different automation or a
different site.

### 4. Where requests go

- **A session the operator is working in** (an interactive session): the
  request goes to that session's chat. If he does not answer there within
  10 minutes, it also goes to WhatsApp.
- **Background work** (bots, reminder fires, tasks, pipeline steps): the
  request goes to the operator's WhatsApp DM and to the dashboard.
  - On WhatsApp he answers in plain words. The ADR-036 interpreter reads
    his message with a code-built list of pending requests (request number,
    a code-written description of the action, the allowed answers); it
    never receives model output or text from outside. Code runs the answer
    only for a request the list showed, bound to its request number and
    hash. ADR-036's confirmation rules apply: an answer from a voice note
    or a forwarded message, and a request the interpreter inferred while
    several wait, are confirmed first.
  - The dashboard shows Allow and Deny buttons for each request; they
    need the operator confirmation of §6.
  - WhatsApp messages are code-owned texts sent through `outbound_queue`
    (target policy, secret filter) to the operator's DM only.
- **Every request** is listed in the "what needs you" view (ADR-046),
  whichever channel it went to.

### 5. Expiry

- A request from background work expires after 30 minutes
  (`[approvals] background_expiry_minutes`).
- A request from a chat waits until the operator answers it or sends a new
  message in that chat. A new message ends the request.
- Both values are settings in `nucleus.toml`.

An expired request is closed; the action needs a new request.

### 6. Operator confirmation on the dashboard

The dashboard has no login (ADR-015): any process that reaches it over the
tailnet can call its routes, including a worker machine or an injected
session. The routes that change state on the operator's behalf therefore
require a fresh operator confirmation that code cannot produce:

- **Covered routes:** Allow and Deny of an approval request (this ADR and
  ADR-041 delete escalations), accept of a skill or knowledge suggestion
  (ADR-038, ADR-042), the broker unlock and the input of the live login
  view (ADR-045), and every one of these reached from the "what needs you"
  view (ADR-046).
- **Confirmation:** a passkey (WebAuthn, for example Touch ID or Face ID)
  or a TOTP code (footnote 5).
- **Duration:** one confirmation unlocks that browser for 15 minutes, a
  `nucleus.toml` setting. The unlock is held in an HttpOnly, same-site
  cookie of that browser only. A request without a valid cookie is refused
  and the page asks for a new confirmation.
- **Other routes:** every other dashboard route keeps ADR-015's
  tailnet-only model.
- **WhatsApp:** decisions made in the operator's WhatsApp DM are
  unchanged: the ADR-036 interpreter and the operator-identity checks
  decide them.

Residual: during the 15 minutes, automation that drives the operator's own
browser could act through the cookie. Nucleus sessions never drive the
operator's own browser; their browsers are the isolated browsers of
ADR-022.

### 7. Trust anchors and residuals

Sessions run as the operator's OS user. What an approval depends on is
protected in layers; the write sandbox of ADR-041 §2 is the layer that
makes them hold against a session that tries on purpose, and while it is
off the residuals below remain.

| Anchor | Protection now | Closed by the sandbox |
|---|---|---|
| The operator's answer in a chat | Read only from the `UserPromptSubmit` hook input, never from the transcript; the hook refuses tool calls that run the hook by hand or type an answer into a tmux pane | `denyWrite` on the store and `denyRead` on the approvals key: a forged hook run inside a sandboxed command cannot record a decision |
| The operator's terminal (`allow`, `rules add`, `seal`) | No Claude session among the ancestors **and** a TOTP code typed on `/dev/tty`; without a TOTP secret these commands refuse | `denyRead` on the TOTP secret |
| `memory/approvals.db`, `memory/authorization-epoch.json` | Every row and the marker carry an HMAC under the approvals key (`~/.config/nucleus/approvals-key`, outside the workspace, path fixed in code); a row that does not verify grants nothing and is not listed; the hook refuses commands and file tools that name them | `denyWrite` on both, `denyRead`+`denyWrite` on the key |
| `nucleus.toml`, `.env` (enabled, scope, times, operator addresses, the dashboard's confirmation and secret file) | `nucleus approvals seal` stores them with an HMAC outside the workspace; once sealed the workspace values are ignored; a seal that does not verify keeps approvals on; the hook refuses writes to both files while unsealed | `denyWrite` on the seal file |
| The hook binary and wrapper, the Claude Code settings files, git's hooks folder | The hook runs a copy outside the workspace (`~/.local/share/nucleus/hooks`); the hook refuses writes to these paths | `denyWrite` on them |
| `git push` | The PreToolUse hook and git's pre-push check, which compares the URL, each commit and each remote ref with the approval | Programs that turn git's hooks off without naming it in the command |

Residuals while the sandbox is off:

- A session that reads the approvals key or the TOTP secret (both are files
  of the same user) can forge rows, a seal, or codes. A session can also
  start a process outside its own process tree (a new tmux server or
  window) that looks like the operator's terminal; it still needs a TOTP
  code there.
- A program or inline code that writes a protected file without naming it
  in the command (a path built at run time) is not seen by the hook.
- A session that saved a row or the epoch marker while they were valid can
  write that copy back: the MAC verifies. It can repeat an approved action
  once more within its grant time, or bring back an earlier epoch.
- A session can type `allow #N` into its own tmux pane with a command the
  hook does not recognise as typing.
- The browser page and field values come from the session transcript.
- The ADR-036 WhatsApp rows (`memory/work.db`, `memory/whatsapp.db`) are
  files the session can write; ADR-033 records the same limit.

## Consequences

- Each action in the scope stops at the hook until the operator answers.
  Background work that reaches one waits up to 30 minutes, then fails that
  step.
- Rule 6 and the push-after-review rule are enforced by code for the
  actions in the scope.
- The job-application automation runs unattended only on sites with a
  saved rule.
- Approvals use the WhatsApp interpreter path and the dashboard; no new
  command syntax is added.
- Approving, accepting or unlocking on the dashboard needs a passkey or
  TOTP confirmation at most every 15 minutes per browser (§6).
- The scope list is fixed in code and configuration. An action outside it
  is decided by ADR-003's two levels as before.

## Rejected alternatives

- **Covering social media, GitHub comments outside the pipeline, and
  payments.** Nucleus does not do these and will not, so no rule is needed.
- **Approvals for WhatsApp messages.** The target policy and the allowed
  IDs already limit who the bot can reach. The planned contacts feature
  adds one case (footnote 1).
- **An ntfy push with Allow and Deny buttons now.** It needs the phone on
  the tailnet and a new authenticated endpoint. It is added later only if
  WhatsApp is too slow (footnote 2).

## Open questions / footnotes

1. The future contacts feature (the bot talking with selected people) asks
   before a first message that the bot starts by itself to a contact.
2. ntfy push with Allow and Deny buttons (ADR-037): later, only if WhatsApp
   is too slow. It needs the phone on the tailnet and a new authenticated
   endpoint.
3. Decided at build time: the sites are configured (`[approvals]
   form_sites`); a browser call that can submit is in scope when the
   session's current page, read from the browser tools' results in the
   transcript, is on one of them, and the field-values hash covers every
   browser call since the page loaded except pure reads.
4. Decided at build time: the store is `memory/approvals.db`, written only
   through `nucleus_core::approvals::store`, one `BEGIN IMMEDIATE`
   transaction per transition.
5. Decided at build time: the TOTP secret
   and the passkey store are files of mode 0600 under `~/.config/nucleus/`,
   outside the workspace; the hook refuses reads and writes of both, and
   the ADR-041 sandbox denies them when it is on. The TOTP secret is made in the
   operator's terminal (`nucleus approvals totp-setup`). A passkey is
   registered on the dashboard with a one-time enrollment code that the
   operator's terminal issues (`nucleus approvals passkey-enroll`, with a
   TOTP code; passkeys need a TOTP secret, so none is trusted on first
   use); the dashboard's public origin
   (`NUCLEUS_PUBLIC_URL`, or a `nucleus.toml` override) is the passkey's
   relying party and is sealed with the other approval settings.
6. The authorization epoch (`memory/authorization-epoch.json`) is shared
   with ADR-043: a restore of database snapshots starts a new one, which
   ends every grant, request and confirmation.
7. A task worker on another machine (ADR-047) asks through its node
   daemon; the control plane holds the request and decides it.

## Verification

- Integrity, unit: a request row, a saved rule, the epoch marker or a seal
  written without the approvals key grants nothing; an `allow #N` written
  into the transcript grants nothing; a prompt-hook answer for another
  session's request decides nothing.
- Hook, unit: each action in the scope is refused and records one request
  with its hash; actions outside the scope pass; the same action after an
  approval passes once within 10 minutes, a second attempt and an attempt
  after 10 minutes are refused, and an action with a different hash is a
  new request.
- Resolved action, unit: after an approval of an email command that reads
  its body or recipients from a file, a change to that file's recipients,
  body or an attachment's bytes, with the command text unchanged, changes
  the action hash and the attempt is refused; a browser submission whose
  field values or page origin changed after the approval is refused; a
  script-backed send whose payload the hook cannot resolve is refused with
  the rewrite request.
- Shared record, unit: an approved delete whose command is unchanged but
  whose dry run now gives a different manifest is refused, and a different
  command with the same manifest is refused.
- Saved rules: the automation of a rule on its saved site passes; another
  automation or session on the same site and the same automation on
  another site are refused and asked.
- Routing: a request from an interactive session goes to its chat, and to
  WhatsApp after 10 minutes without an answer; a request from background
  work goes to WhatsApp and the dashboard; every request appears in the
  ADR-046 view.
- Expiry: a background request expires after 30 minutes; a chat request
  ends on a new message in that chat; both values are read from
  `nucleus.toml`.
- Dashboard confirmation: a request to a covered route from a worker
  machine, from a session, or from a browser without the cookie is
  refused; after a passkey or TOTP confirmation the same browser's request
  passes; 15 minutes later (or after the changed `nucleus.toml` value) the
  cookie no longer passes and a new confirmation is asked; the cookie is
  HttpOnly and same-site; a route outside the covered list still works
  without a confirmation from a tailnet device.
- Interpreter: shared vectors for plain-word answers bound to a request
  number; a request not in the list is refused; voice notes, forwards and
  an inferred request with several waiting get a confirmation question.
- Real session (opt-in, `nucleus-test-*` tmux session): a session runs an
  in-scope action, is refused, ends its turn with "waiting for approval
  #N", receives the typed approval message, runs the action once and is
  refused on a repeat. The same test runs in a bot session, because global
  hooks run in bot sessions too.
