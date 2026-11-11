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
| WhatsApp operator and autonomous turns | the turn tracker's `turn_end` | the stores, `nucleus actions check` (the operator's own DM: everything; any other chat: its own chat's actions, see "Scope") | `ChatActor.checked` in `chat_engine.ts`, before `outbound_queue` |
| WhatsApp task digest turn | the digest turn | the stores, from the task's start (see "Task results") | same; the task's own notes are added too |
| Discord bot | `AskResult.tool_failures` (the ask's transcript range) | the stores (operator scope) | `checked_output::check_reply` in `messaging/discord/src/lib.rs` |
| Dashboard chat | same | same | `complete_turn` in `nucleus-dashboard/api/src/handlers/chat.rs`; the stored and shown message carries the notes |
| Skill-fires | `OneShotOutcome.tool_failures` | same | `deliver_skill_fire` in `chores/reminders/src/lib.rs`, after `strip_post_marker` |
| Task results | every turn of the worker session | same, from the claim time | `run_worker` in `core/src/tasks.rs`; stored in `tasks.result_notes` |

The notes go through the reply's own delivery path: on WhatsApp the
annotated text is what is queued in `outbound_queue`, so the target policy,
the secret filter and the persona formatting apply to it; on Discord the
annotated text is chunked like the reply (the Discord bot's conversational
path does not redact; that predates ADR-044).

A skill-fire whose post is `HEARTBEAT_OK` is not checked: that reply is
silent bookkeeping, and a note would turn it into a message.

## Decisions on the open points

### Footnote 1 — when a reply "mentions" a failure

Both candidates of the ADR, combined: a reply mentions a failure when it
contains

- a statement of failure from a fixed English and Portuguese word list
  (`FAILURE_WORDS`: "fail…", "error…", "unsuccessful", "went wrong", "timed
  out", "could not", "unable", "refused", "denied", "blocked", "falh…",
  "erro…", "deu errado", "sem sucesso", "não consegui", "não foi possível",
  "bloquead…", …) that no negation denies: a negation right before it ("no
  errors", "without any errors", "didn't fail", "não houve erros", "nenhum
  erro", `NEGATED_BEFORE`), "-free"/"free" right after it ("error-free",
  `NEGATED_AFTER`), or a word ending in "less" ("errorless") is not a
  statement of failure; or
- the tool's name (case-insensitive) as a whole token, or for an MCP tool
  (`mcp__server__tool`) the last part of its name as a whole token: "read"
  inside "ready" is not a mention of `Read`.

Rust (`failures.rs`) and TypeScript (`checked_output.ts`) run the same
adversarial vectors from `core/testdata/checked_output_vectors.json`.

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
and `.`/`!`/`?` before white space); a question is skipped. Each sentence is
lowercased, stripped of Markdown emphasis and list markers, contractions are
expanded ("I've" → "I have"), and it is split into **clauses** at `,` `;`
`:` followed by white space, at a dash between spaces, and at "and", "but",
"then", "so", "while", "e", "mas", "então", "depois", "porém",
"enquanto". Every clause is checked on its own:

- Patterns per kind come in three forms. An English **active** verb ("sent",
  "pushed", "scheduled") counts only when its subject is the assistant: the
  words before it in the clause, after auxiliaries and adverbs ("have",
  "just", "already"), are empty or end with "I"/"we". An empty subject takes
  the subject of the sentence's previous clause, so in "You pushed the
  branch and opened a PR" both verbs are the operator's, and "The files you
  sent me" is not a send. A **passive** form ("message sent", "reminder #4
  was cancelled", "the reminder fired") and a Portuguese **first-person**
  verb ("enviei", "agendei") carry their own subject.
- A match does not count when, before it in its clause, there is a negation
  ("I did not send", "não enviei"), a condition ("If I pushed the branch",
  "se eu enviei"), or a modal or future auxiliary right before the verb ("I
  will have scheduled", "I would have sent"). A negation does not reach the
  next clause: "I didn't send it, but I pushed the branch" is a push.
- A clause that names another channel (e-mail, SMS, Slack, Telegram,
  LinkedIn, Signal, iMessage) or a code object (commits, branch, code, PR)
  yields no WhatsApp send; "scheduled" in a clause about a calendar,
  meeting or event is not a reminder. A clause yields at most one statement
  per kind, and a WhatsApp send only when no other kind matched in it, so
  "I sent the PDF and scheduled a reminder" yields both, and "enviei os
  commits" is a push.
- Every kind of the ADR's table has patterns, in both languages, also task
  finished ("I completed task ab12cd34", "a tarefa foi concluída"), task
  delivered ("I delivered the result of task ab12cd34", "o resultado foi
  entregue") and reminder fired ("the reminder fired", "o lembrete #12
  disparou").
- Each statement keeps its **details**: a reminder number (`#12`), a work
  item (`item #4`, or the pipeline branch `nucleus/item-4`), an 8-character
  task id, a URL (for a pipeline kind also taken from the sentence when the
  clause has none: "I opened a draft PR: https://…"), the medium of a send
  (document, image), its recipient (the operator: "you", "your DM", "aqui",
  "te"; a group; a named third party: "to the accountant", "para o João"),
  and the clause's content words (four letters or more, minus stop words and
  the action vocabulary: "dentist" in "I scheduled the dentist reminder").
- At most 12 statements per reply are checked against the stores
  (`MAX_CHECKED_STATEMENTS`); the rest are "not checkable" per kind, without
  store reads.

Matching (`actions.rs`). A statement is bound to a record before a record
confirms it. Within the window, the **candidates** are the rows of its
kind; then:

- no candidate → **not found**;
- a candidate bound to the statement's details → **confirmed**;
- candidates, none of which can be bound → **not checkable**. An unrelated
  row never confirms a specific claim.

| Kind | Candidates | Bound when |
|---|---|---|
| WhatsApp message | `outbound_queue` rows, not failed, whose source is a session's own send (`enqueue-media`, `braindump-ack`); in a chat's scope only rows to that chat. Reminder, task-result, pipeline rows and the engine's own replies are not a session's send. | the medium matches the row's kind (document, image) and the recipient matches the target (a group; the operator → not a group); a named third party is never bound |
| reminder scheduled | with `#n`: reminder `n` exists (else not found); else reminders created in the window, not `created_by = 'system'` | a content word is in the title or body |
| reminder cancelled | with `#n`: reminder `n` is `cancelled`; else `cancel_recorded_at` in the window | same |
| reminder fired | `reminder_fires` with success, in the window of `earlier_lookback_hours` (a fire is not the turn's own act); with `#n`: that reminder's | same |
| task started, finished, delivered | with an id: the task's own row has `created_at` / `finished_at` / `delivered_at` (else not found); else tasks with that time in the window | a content word is in the title |
| push, draft PR, issue comment | with `item #n` or `nucleus/item-n`: item `n`'s own column decides (found or not found); with a URL: the item whose `pr_url` / `comment_url` it is decides, a URL of no item is **not checkable** | otherwise always **not checkable**: a pipeline row of another item must not confirm a push or PR the session made outside the pipeline |
| Discord message | none | **not checkable** |

In a chat's scope (see "Scope"), statements about reminders and the issue
pipeline are **not checkable**: those stores are the operator's and are not
read for another chat.

The window starts `[checked_output] lookback_mins` (10) before the turn
started, or `earlier_lookback_hours` (168) before when the sentence names an
earlier time ("yesterday", "earlier", "ontem", "mais cedo", "semana
passada", a weekday). Statements about the turn's own work are the case the
ADR targets; a narrow window keeps an older action of the same kind from
confirming a claim the turn did not carry out. The cost: a reply that
reports an older action without naming a time or a reference gets a "not
found" note.

Every store is opened read-only once per check. Each query selects with
`time_col >= <since to the second>` (the stores write UTC RFC 3339, so the
text comparison is exact to the second and an index on the column serves
it), newest first, at most 200 rows; the exact comparison is done after
parsing.

A check that cannot read a store adds `check_failed` ("…were not checked: a
store could not be read"); the details go to the log only, so no path or
database error reaches the operator. A missing store file is not an error:
it has recorded nothing.

### Footnote 4 — the action list's range and size

The list covers the last `[checked_output] list_hours` (24) hours — one
daily compaction cycle — and holds at most `list_max_entries` (150) entries
and 12 KiB, header included; the newest entries are kept. Each store query
reads at most `list_max_entries` rows (the newest of its time column) and
counts the rest with `COUNT(*)` only when it reached that cap, so a large
backlog does not grow the work. 12 KiB is far below the 64 KiB
typed-prompt limit of the summary turn. An entry holds the time (in
`NUCLEUS_TZ`), the kind, the store identifier (`outbound #12`, `reminder #3
"title"`, `task ab12cd34 "title"`, `item #4`) and row facts (source, status,
target class "a DM"/"a group", schedule, pull request URL). Never a message
body, a brief or a JID. The chat engine's acknowledgements and progress
messages are left out; its replies are kept, because "was it sent?" about a
reply is the failure that started this ADR.

The header says what absence means. With every recorded entry shown: "one
that is not listed was not recorded". With entries left out: how many older
recorded actions are not shown, that a missing action may still have been
recorded, and not to say it was not done. Both name the kinds that are never
recorded.

### Scope

| Who | Scope (`ListScope`) | Decided by |
|---|---|---|
| The operator's own WhatsApp DM | everything (`Operator`) | `isOperatorId` (his phone digits, `WHATSAPP_OPERATOR_LIDS`, or a LID the live mapping resolves to his phone), passed to the engine as `isOperatorChat`; a missing or failing check is not the operator |
| Any other WhatsApp chat: a group, another allowed contact's DM | its own chat (`WhatsappChat`): the messages queued to it and the tasks it started (`origin = whatsapp-dm`, `origin_ref` = the chat) | same |
| Discord, the dashboard chat, skill-fires, task workers | everything | the code that delivers their replies (in process) |

The pool does not decide: the operator's DM and another contact's DM share
the `dm` pool. The scope applies to the list at session start, the list of
the daily summary turn and the reply checks.

`nucleus actions` decides the scope from the process tree (`core/src/caller.rs`),
as `nucleus tasks` does, never from a flag: the operator and a detached
process (the WhatsApp bot) may read everything or one chat (`--chat`); a DM
chat session with a task scope reads only its own chat (`--chat` naming
another is refused); a chat session without a scope (the group session), a
task worker, any other Nucleus session and an unidentified caller are
refused. As for the tasks CLI, these checks are not isolation (ADR-033).

### Footnote 5 — kinds without a durable record

Not designed here. Discord sends and pushes outside the work pipeline stay
"not checkable", and the action list's header says their absence means
nothing.

### Footnote 6 — the WhatsApp start text

The list is appended to the system prompt (`--append-system-prompt`) of
each session of the DM pool at every spawn and every resume
(`ChatActor.startText`), in that chat's scope (see "Scope"): the operator's
DM gets every recorded action, another allowed contact's DM only its own
chat's. It is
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
- `whatsapp.db` `session_inbox.reply_notes` and `reply_check_since` (added
  by both the bot and `whatsapp_queue::open`): the notes a producer attaches
  to a reply request, and the time the reply's statements are checked from.
  Both are written by the `INSERT` that makes the request visible: the bot
  never claims a request without them.

## Task results

The worker collects the unanswered failures of every turn of its session
(the result answers the brief across all of them) and checks the result's
statements from the claim time. The notes are written to `result_notes`
before the terminal transition, so a delivery by the worker or by a sweep
carries them. At most 60 lines are kept; `[tasks.texts] notes_dropped`
counts the rest.

Every delivered message carries at most 6 note lines and 600 characters of
notes; `[tasks.texts] notes_more` counts the rest and names `nucleus tasks
output <id>`, which prints all kept notes. A note line is never cut.

- WhatsApp digest request: the body has a "Checks by Nucleus" section (the
  session is told Nucleus adds them, so it does not repeat them), and the
  request's `reply_notes` makes the bot add them below the digest. The
  digest's own statements are checked too: a digest is new model output and
  can state an action the task did not do. Its window starts at the task's
  start (`reply_check_since`), so a statement the digest restates from the
  result finds the task's record, and a new claim ("I started the follow-up
  task") without one gets "not found". Its own tool failures are checked.
- The notice that replaces a missing digest carries the notes.
- Discord: the notes follow the result; the result is cut first to leave
  room for them within 1 900 characters. The body is redacted, then its
  length is checked against Discord's limit of 2 000 characters; while it is
  longer (redaction can lengthen it), the result is cut further. The notes
  are never cut.
- `nucleus tasks output <id>` prints them after the result.

## Summary turn (ADR-025)

`summary_prompt` (Rust) and `summaryPrompt` (TypeScript) append the list
after `SUMMARY_PROMPT`. Rust `SessionPool::daily_compact` takes the list as
an argument (the Discord bot and the dashboard build it once per pass); the
WhatsApp engine reads it per chat with `nucleus actions list`, in the chat's
scope (`--chat <jid>` for every chat but the operator's own DM).

## The WhatsApp bot and `nucleus actions`

The statement patterns and the store reads have one implementation, in
Rust. The bot runs `nucleus actions check --turn-started <time> [--chat
<jid>]` with the reply on stdin and `nucleus actions list [--chat <jid>]` as
asynchronous child processes (`execFile`, stopped after 15 s), so the Node
event loop keeps serving every chat, the queue drain and the socket. Each
chat handles its transcript events in a queue of its own
(`ChatActor.handleEvents`): a turn end waits for its reply's check before
the chat's next event is handled, while the engine's tick, which visits
every chat, does not wait for it. The actor counts as busy until the
reply is queued, so the daily compaction and the idle close wait for it.
The failure rule runs in both languages, with shared vectors, because the
tracker that sees the records runs in both. Without the binary, a reply
that is checked gets the `actionCheckFailed` note and the session starts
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
