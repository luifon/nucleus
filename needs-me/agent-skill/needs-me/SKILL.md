---
name: needs-me
description: "Add, date, edit, complete or list items on the operator's list of things that need him (his 'what needs me' list) with the needs-me program. Use when he says 'add to what needs me', 'put X on my list', 'do it on <day>', 'deadline is <day>', 'mark X done', asks what needs him, or when you are asked to report problems of the list."
---

# needs-me

The operator's list is one SQLite database. Read and write it only with the
program `/needs-me/bin/needs-me`; never open the database file or anything
under `/needs-me/data` directly, and never touch the vault's `.needs-me`
folder. Every command prints JSON on standard output; an error goes to
standard error with a non-zero exit status.

# When to invoke

- He asks to add something to "what needs me" or his list.
- He gives a day to do an item ("on the 5th", "Saturday") or a deadline.
- He asks to mark an item done, change it, or asks what needs him.
- You are the agent that reports the list's problems (see "Problems").

# Steps

## Fields

| Shown to him as | JSON field | Format |
|---|---|---|
| Task | `title` | text, 1 to 300 bytes |
| Category | `category` | an existing category (the `categories` of `list`) |
| Do on | `planned_at` | `YYYY-MM-DD` |
| Deadline | `due_at` | `YYYY-MM-DD` |
| Urgent | `urgent` | `true` / `false` |

Other add fields: `description` (context, links, contacts), `source_url`,
`source` (required; use `operator` for items he dictates), `source_key`
(optional; unique per `source`: the same key with the same details returns
the existing item, the same key with other details is refused).

## List

```bash
/needs-me/bin/needs-me list
```

All open items and the categories. Answer "what needs me" with the items
only, one line each. `list --history` adds completed and cancelled items.

## Add

```bash
echo '{"category":"Home","title":"<task>","source":"operator","planned_at":"2026-12-05"}' \
  | /needs-me/bin/needs-me add
```

Unknown fields are refused. "Do it on X" is `planned_at`; set `due_at` only
when he says it is a deadline. Resolve relative days ("tomorrow",
"Saturday") against today in his time zone.

Every add without a `source_key` files a new item. Before adding an item a
second time (for example after an error), run `list` and check that it is
not there already.

## Edit, done, reopen

Take the item's `updated_at` from `list` or from the add output, then:

```bash
echo '{"expected_updated_at":"<updated_at>","planned_at":"2026-12-05"}' \
  | /needs-me/bin/needs-me edit <id>
```

A missing field keeps its value; `null` clears the description, the link or
a date. Mark done with `"status":"completed"`, reopen with `"status":"open"`,
cancel with `"status":"cancelled"`. `id`, `source`, `source_key` and
`created_at` cannot be edited.

## History

`/needs-me/bin/needs-me history <id>` — the item's original record and every
change, with who made it.

## Categories

`/needs-me/bin/needs-me category-add <name>` — only after he approved the new
category.

## Problems

Items the operator writes as notes in the vault's `2-Daily-Notes/_needs-me/`
folder (by hand, or by his computer while this machine could not be
reached) are filed by a job here every 30 minutes. When a note cannot be
read as tasks, or a run of that job fails, the program records a problem:

```bash
/needs-me/bin/needs-me problems list        # problems not reported yet
/needs-me/bin/needs-me problems ack <id>    # after you told him
```

Each problem has `kind` (`note`: a note was not filed, `detail.file` names
it, `detail.reason` says why, and `detail.archived`, when present, is where
the note is now, in the folder's `filed/<YYYY-MM>/`; `filing-job`: a run of
the job failed, `detail.detail` says how, and the notes wait for the next
run), `subject` and `recorded_at`. Tell him in one or two plain sentences
per problem: the note's file name, what went wrong, where the note is, and
what he can do (write the tasks again as a new note in the folder, or
nothing). Then `ack` it. Do not edit, move or delete a note or anything else
to make a problem go away.

# Failure modes

- **Category refused** (`category not found`): pick one from `categories`;
  add a new one only when he approves it.
- **Edit refused as stale** (`task changed; reload it before editing`): run
  `list` again and retry with the current `updated_at`.
- **Unknown field**: a field name is wrong (for example `due` instead of
  `due_at`). Fix the name; do not drop data.
- **Wrong date field**: "do it on X" is `planned_at`, not `due_at`.
- **Reused key**: the output is an existing item. Check its `created_at`
  before telling him a new item was added.
- **The program cannot open the list** (`there is no ledger at …`, a busy
  database): report it to him as an error of the list; do not retry in a
  loop and do not create a database. During a move of the list the file is
  not there: tell him, and do not create or copy one.
