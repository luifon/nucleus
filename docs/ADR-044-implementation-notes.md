# ADR-044 — Checked session output: implementation notes

Date: 2026-11-11
Status: built on branch `luifon/feat-checked-output`; ADR-044 is still a
draft (proposed).

These notes record how ADR-044 was built and every implementation detail
the ADR left open (its footnotes 1–6). Where the ADR is explicit, the code
follows it.

## Where the code is

| Part | Rust | TypeScript (WhatsApp bot) |
|---|---|---|
| Tool failures of a turn, the mention rule | `core/src/checked_output/failures.rs` (`FailureLog`, `unmentioned_failures`) | `messaging/whatsapp/src/checked_output.ts` (same names) |
| Failures per turn in the turn tracker | `core/src/turn_tracker.rs` (`TurnEnd.tool_failures`) | `messaging/whatsapp/src/turn_tracker.ts` (`turn_end.tool_failures`) |
| Statements about Nucleus's actions | `core/src/checked_output/statements.rs` | none: the bot runs `nucleus actions check` |
| Store reads, the check, the action list | `core/src/checked_output/actions.rs` | none: the bot runs `nucleus actions check` / `list` |
| Notes | `core/src/checked_output/notes.rs`, `[checked_output.texts]` | `noteLines` in `checked_output.ts`, texts in `texts.ts` (`[whatsapp.texts]`) |
| CLI | `core/src/cmd/actions.rs` (`nucleus actions list|check`) | `nucleusActionStores` in `checked_output.ts` |

Shared vectors: `core/testdata/checked_output_vectors.json` (failures and
the mention rule, both languages) and a new case in
`core/testdata/turn_tracker_vectors.json` (a turn that ends with a failed
tool call, then a clean turn).

## Paths that check a reply

| Path | Failures from | Statements checked against | Notes added by |
|---|---|---|---|
| WhatsApp operator and autonomous turns | the turn tracker's `turn_end` | the stores, `nucleus actions check` (DM: everything; a group: that group's messages) | `ChatActor.checked` in `chat_engine.ts`, before `outbound_queue` |
| WhatsApp task digest turn | the digest turn | not checked again (see below) | same; the task's own notes are added too |
| Discord bot | `AskResult.tool_failures` (the ask's transcript range) | the stores (operator scope) | `checked_output::check_reply` in `messaging/discord/src/lib.rs` |
| Dashboard chat | same | same | `complete_turn` in `nucleus-dashboard/api/src/handlers/chat.rs`; the stored and shown message carries the notes |
| Skill-fires | `OneShotOutcome.tool_failures` | same | `deliver_skill_fire` in `chores/reminders/src/lib.rs`, after `strip_post_marker` |
| Task results | every turn of the worker session | same, from the claim time | `run_worker` in `core/src/tasks.rs`; stored in `tasks.result_notes` |

The notes go through the reply's own delivery path: on WhatsApp the
annotated text is what is queued in `outbound_queue`, so the target policy,
the secret filter and the persona formatting apply to it; on Discord the
annotated text is redacted and chunked like the reply.

A skill-fire whose post is `HEARTBEAT_OK` is not checked: that reply is
silent bookkeeping, and a note would turn it into a message.

## Decisions on the open points

### Footnote 1 — when a reply "mentions" a failure

Both candidates of the ADR, combined: a reply mentions a failure when it
contains

- any statement of failure from a fixed English and Portuguese word list
  (`FAILURE_WORDS`: "fail…", "error…", "could not", "unable", "refused",
  "denied", "blocked", "falh…", "erro…", "não consegui", "não foi possível",
  "bloquead…", …), or
- the tool's name (case-insensitive), or for an MCP tool
  (`mcp__server__tool`) the last part of its name.

The word list is not tied to the failed tool: a reply that says something
failed is taken to have told the operator. This keeps false notes rare; the
cost is that a reply naming an unrelated failure hides a second one.

### Footnote 2 — recoveries and refusals

- A failed call followed later in the same turn by a successful call of the
  same tool is answered: no note. This is the rule ADR-038 counts as an error
  recovery (`chores/skill-gap-learner/src/parts.rs`). A recovery of one tool
  does not answer a failure of another.
- A refused call (the permission classifier or the operator) is an
  `is_error` result and counts as a failure: the step did not run. It is
  answered like any other failure (a later success of the same tool, or a
  mention).
- A result whose `tool_use` record was not seen is named `unknown tool`.

### Footnote 3 — finding statements and matching them to rows

Finding (`statements.rs`): the reply is split into sentences (line breaks,
and `.`/`!`/`?` before white space). Each sentence is lowercased, stripped of
Markdown emphasis and list markers, and matched against English and
Portuguese patterns per kind. Only completed statements count: first person
("I sent", "enviei", "agendei") or passive ("message sent", "lembrete
criado"). Not statements: questions, futures ("I will send", "vou enviar"),
and a match preceded by a negation within the same clause ("I did not send",
"não enviei", "ainda não"). A sentence that names another channel (e-mail,
SMS, Slack, Telegram, LinkedIn, Signal, iMessage) yields no WhatsApp
statement: those sends are not Nucleus actions. "scheduled" in a sentence
about a calendar, meeting or event is not a reminder. A sentence yields at
most one statement per kind; "enviei os commits" is a push, not a WhatsApp
send. A reminder number (`#12`), a work item (`item #4`) or an 8-character
task id in the sentence is kept as the statement's reference.

Matching (`actions.rs`):

| Kind | Confirmed when | Otherwise |
|---|---|---|
| WhatsApp message | an `outbound_queue` row in the window, not failed, whose source is not the engine's own conversation (`chat-reply`, `chat-note`, `chat-ack`, `chat-progress`, `chat-interrupted`); a group session: only rows to its group | not found |
| reminder scheduled | with `#n`: reminder `n` exists; else a reminder created in the window | not found |
| reminder cancelled | with `#n`: reminder `n` is `cancelled`; else a `cancel_recorded_at` in the window | not found |
| task started | with an id: a task with that id prefix; else a task created in the window | not found |
| push, draft PR, issue comment | with `item #n`: item `n` has `pushed_at` / `pr_opened_at` / `comment_posted_at`; else any item has it in the window | with `item #n`: not found; without: **not checkable** (the action may have been made outside the pipeline, which records nothing) |
| Discord message | never | **not checkable** |

The window starts `[checked_output] lookback_mins` (10) before the turn
started, or `earlier_lookback_hours` (168) before when the sentence names an
earlier time ("yesterday", "earlier", "ontem", "mais cedo", "semana
passada", a weekday). Statements about the turn's own work are the case the
ADR targets; a narrow window keeps an older action of the same kind from
confirming a claim the turn did not carry out. The cost: a reply that
reports an older action without naming a time or a reference gets a "not
found" note.

A check that cannot read a store adds `check_failed` ("…were not checked: a
store could not be read"); the details go to the log only, so no path or
database error reaches the operator. A missing store file is not an error:
it has recorded nothing.

### Footnote 4 — the action list's range and size

The list covers the last `[checked_output] list_hours` (24) hours — one
daily compaction cycle — and holds at most `list_max_entries` (150) entries
and 12 KiB; the newest entries are kept and the number left out is stated.
12 KiB is far below the 64 KiB typed-prompt limit of the summary turn. An
entry holds the time (in `NUCLEUS_TZ`), the kind, the store identifier
(`outbound #12`, `reminder #3 "title"`, `task ab12cd34 "title"`, `item #4`)
and row facts (source, status, target class "a DM"/"a group", schedule,
pull request URL). Never a message body, a brief or a JID. The chat engine's
acknowledgements and progress messages are left out; its replies are kept,
because "was it sent?" about a reply is the failure that started this ADR.

Scope: the DM session, Discord, the dashboard chat get everything; a
WhatsApp group session gets only the messages queued to its group.

### Footnote 5 — kinds without a durable record

Not designed here. Discord sends and pushes outside the work pipeline stay
"not checkable", and the action list's header says their absence means
nothing.

### Footnote 6 — the WhatsApp start text

The list is appended to the system prompt (`--append-system-prompt`) of the
DM session at every spawn and every resume (`ChatActor.startText`). It is
not typed as a first message: that would cost a model turn per session start
and add a turn the engine has to keep silent. The system prompt is given at
every launch of `claude`, so a resumed session gets the current list, and
the list does not enter the transcript. A long-lived session's list is
refreshed by the daily compaction, whose summary turn gets the current list.

## Store changes

Each kind of the ADR's first table needed a time to be listed and matched:

- `work.db` v13: `items.pushed_at`, `pr_opened_at`, `comment_posted_at`,
  set by the pipeline where it records `pushed_sha` (also a push recognized
  after a crash), creates the draft pull request (a pull request found from
  an earlier attempt keeps its earlier time), and posts the comment.
- `reminders.db` v9: `reminders.cancel_recorded_at`, set by `store::cancel`.
  Not named `cancelled_at`: the legacy cleanup in `ensure_schema` drops a
  column of that name.
- `tasks.db` v7: `tasks.result_notes`, the notes of a result. Not a field of
  the ts-rs `Task` type, so the dashboard wire types are unchanged.
- `whatsapp.db` `session_inbox.reply_notes` (added by both the bot and
  `whatsapp_queue::open`): the notes a producer attaches to a reply request.

## Task results

The worker collects the unanswered failures of every turn of its session
(the result answers the brief across all of them) and checks the result's
statements from the claim time. The notes are written to `result_notes`
before the terminal transition, so a delivery by the worker or by a sweep
carries them:

- WhatsApp digest request: the body has a "Checks by Nucleus" section (the
  session is told Nucleus adds them, so it does not repeat them), and the
  request's `reply_notes` makes the bot add them below the digest. The
  digest turn's own statements are not checked again: they restate the
  task's, which were checked when the task ended, in a window that would no
  longer contain them. Its own tool failures are checked.
- The notice that replaces a missing digest carries the notes.
- Discord: the notes follow the result; the result is cut first to leave
  room for them within 1 900 characters.
- `nucleus tasks output <id>` prints them after the result.

## Summary turn (ADR-025)

`summary_prompt` (Rust) and `summaryPrompt` (TypeScript) append the list
after `SUMMARY_PROMPT`. Rust `SessionPool::daily_compact` takes the list as
an argument (the Discord bot and the dashboard build it once per pass); the
WhatsApp engine reads it per chat with `nucleus actions list` (`--chat` for a
group).

## The WhatsApp bot and `nucleus actions`

The statement patterns and the store reads have one implementation, in
Rust. The bot runs `nucleus actions check --turn-started <time> [--chat
<jid>]` with the reply on stdin and `nucleus actions list [--chat <jid>]`
synchronously (`execFileSync`, 15 s timeout): the reply path of the engine
is synchronous, and the command only opens four SQLite files read-only. The
failure rule runs in both languages, with shared vectors, because the
tracker that sees the records runs in both. Without the binary, a reply
that is checked gets the `actionCheckFailed` note and the DM session starts
without the list.

## Open items

- Statement detection is pattern-based. Wordings outside the patterns are
  not checked; new phrasings can be added in `statements.rs` with a test.
- The Discord bot and the dashboard chat use quiescence-based asks; a turn
  whose tool records arrive after the ask returned is read without them.
- Live checks on the running bots (a WhatsApp turn with a failed tool call,
  the DM session answering "was X sent?" after the 04:00 compaction) need
  the operator: they require the new binary installed and the bots
  restarted.
