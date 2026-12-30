# ADR-055 — The vault layout without an inbox and a slipbox

Date: 2026-12-21
Status: accepted, implemented.
Amended 2026-12-30: daily notes are in year and month folders ("Daily notes
in year and month folders" below), and the vault check accepts them there
("Daily notes in the vault check" below).

Supersedes the folder list, the unclassified-note rule and the Slipbox
part of [[ADR-005]]. Changes [[ADR-035]] (search exclusions, vault check),
[[ADR-051]] (folder of the offline notes, Projects widget) and [[ADR-014]]
(folder names).

## Context

The vault had eight top folders. Two of them were hardly used: `0-Inbox`
held a few account notes and the needs-me notes, and `6-Slipbox` held only
its own list note. Four kinds of note had no place of their own:

- The current record of a subject, which a session must read before it acts,
  was stored in a project, in an area or in Main Notes.
- Handoff notes between sessions were in many folders.
- HTML pages were in project and area folders, next to notes of every kind.
- All projects were in one list, whether they were client work, tools for
  the operator's own use or product ideas.

## Decision

Seven top folders. CLAUDE.md Rule 9 has the writing rules.

| Folder | Holds |
|---|---|
| `1-Main-Notes/<subject>/` | Current-state notes; `handoff/` below it holds the handoff notes between sessions |
| `2-Daily-Notes/` | Daily notes, in `<year>/<MM-Month>/`. `_needs-me/` (with `filed/` below it) holds the offline notes of the operator's list |
| `3-Projects/<group>/<project>/` | Projects. The group is `Contracts`, `Personal` or `Products` |
| `4-Areas/<area>/` | Responsibilities that belong to no single project. `Accounts` holds account notes and recovery codes |
| `5-Resources/<topic>/` | Reference material |
| `6-Pages/<owner>/` | Every HTML page, each with a note of the same name |
| `7-Archives/` | Inactive items under the full path they had |

Two rules hold for every session: it updates a current-state note when the
note's subject changes, and it writes a handoff note at its end or before its
context is compacted, when work stays open. No Nucleus code enforces them.

A note that fits no folder is no longer put aside. The session asks the
operator; when nobody can answer, it appends the text to the daily note of
the day and says that the place is undecided.

**Daily notes in year and month folders (2026-12-30).** A day's note is
`2-Daily-Notes/<year>/<MM-Month>/YYYY-MM-DD.md`, for example
`2-Daily-Notes/2026/12-December/2026-12-29.md`. The month folder has two
digits, a hyphen and the English name, `01-January` to `12-December`. A
weekly review (`2026-W21.md`) is directly in the year folder, a monthly
review (`2026-05.md`) in its month folder. `_needs-me/` stays directly in
`2-Daily-Notes/`. Reason: before, all daily notes were in one folder, and
with a note for each day it became too long to read.

A writer makes a missing year or month folder without asking. It does not
make the list notes of these folders; on the operator's machine a job makes
them. A link to a day's note has its path, because another note can have the
same date as its name, and a link by name alone then opens the other one.

## What changed in Nucleus

The change of the top folders of 2026-12-21 is a hard cut: no code reads or
writes the old folders, and no code accepts both layouts. The vault must be
moved before this version runs (README, "Install the new vault layout"). This
is not about the year and month folders of the daily notes: the vault check
accepts their old and new places ("Daily notes in the vault check" below).

- **Offline notes of the operator's list.** The default folder is
  `2-Daily-Notes/_needs-me/` (`core/src/attention/remote.rs`,
  `NOTES_FOLDER`). The program that files them reads its folder from
  `notes_dir` in `needs-me.toml`, and the path unit watches the folder it
  names, so both files change on the machine that files. That program needs
  no new build: it accepts any folder.
- **Projects of the Home page.** A project is a folder two levels below
  `3-Projects` with a hub note. A list note of a group and a note directly
  in `3-Projects` are not projects. The widget's `filters` and the keys of
  `NUCLEUS_HOME_PROJECT_REPOS` still name the project folder alone, without
  its group; two projects with one name in different groups share an entry.
- **Recent notes** come from the folders `1-` to `6-`. As before, a path with
  a part that starts with `_` is left out, so the notes in `_needs-me/` are
  not recent notes. In `0-Inbox/Needs-me/` they were.
- **Search exclusions.** The floor has a new entry, `**/4-Areas/Accounts`.
  It covers the area and its archived path. Nothing in it is searched,
  listed by the vault check, or opened by the dashboard. The Areas tile
  shows the area's name with a folder link and no note, as it does for the
  homelab area. The changed floor rebuilds the search index once, at the
  next search.
- **Sync exclusions.** `nucleus vault-sync stignore` writes the floor into
  Syncthing's ignore file, so the accounts area is not synced to other
  machines, like the homelab area. The same command lists every other
  credential note by its exact path. Those paths change with the move, so
  the command must run after the move and before Syncthing starts again;
  otherwise Syncthing sends the moved credential notes to the other machine.
  The command now keeps every line it does not own, also inside its block;
  before, it replaced the whole block and lost rules that a person or an
  earlier version had put there.
- **File names of offline notes.** A note that Nucleus writes leaves the
  words of the exclusion floor out of its file name. A title such as "Reset
  password" gave a name that Syncthing does not copy, so the note was never
  filed. A note that a person names so is still not copied.
- **Vault check.** The stale-inbox finding is removed, with its setting
  `inbox_max_age_days` (an install that still has it gets one warning line),
  its count in the report and its column in `memory/vault_check.db`
  (migration 4; the old counts of that column are deleted, the other counts
  of every run stay). `orphan_exempt` no longer names the inbox.
  `duplicate_exempt` is no longer empty by default: it holds
  `**/handoff/**`, because the handoff notes of a subject are a dated series
  by design.
- **Daily notes in the vault check.** Since 2026-12-30 a daily note is a note
  directly in `2-Daily-Notes/`, directly in a year folder of it (`2026/`,
  four digits), or directly in a month folder of a year folder
  (`2026/12-December/`: `01` to `12`, a hyphen and a name). Before, only a
  note directly in `2-Daily-Notes/` was one. Three duplicate checks skip
  daily notes: `duplicate_name`, `dated_series` and `similar_title`. The
  fourth, `duplicate_content` (near-identical text), compares every note of
  60 words or more, also daily notes. All four read the notes in
  `_needs-me/`, at any depth, as they did in the old folder, and the notes in
  every other subfolder. The orphan check exempts everything below
  `2-Daily-Notes/` by default. The rule is `is_daily_note` in
  `core/src/vault/check.rs`; it has no setting. It accepts all three places
  at the same time, so those three checks skip a daily note before, during
  and after its move into a month folder.

## Alternatives

- **Keep `0-Inbox` for the needs-me notes only.** Rejected: sessions would go
  on putting unclassified notes there.
- **Exclude every folder named `accounts`.** The homelab rule works by the
  name at any depth. `Accounts` is also an ordinary name for a project
  folder, so the rule names the area.
- **Accept both layouts for a while.** Rejected: a writer that falls back to
  the old folder creates it again, and nothing files the notes in it.

## Limits

- `[vault_check]` lists in an installed `nucleus.toml` replace the defaults.
  A glob that names a moved folder matches nothing until it is changed by
  hand.
- The names of the three groups are a rule for writers. The Home page reads
  every folder directly below `3-Projects` as a group.
