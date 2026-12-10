# ADR-054 — The calendar from a delivered file

Date: 2026-12-09
Status: accepted, implemented.

**2026-12-10:** ADR-052's eleventh round removed the terminal command
`nucleus home calendar`; "The tile" below now names only the dashboard
route.

## Problem

The dashboard's Home calendar tile reads the calendar live: it runs a
reader app on the operator's computer, which asks the system calendar for a
range of days (`core/src/home/calendar.rs`, setting
`NUCLEUS_HOME_CALENDAR_APP`). The main dashboard now runs on the home
server, where no reader app exists, so the tile there has no calendar.
Agents of the external agent platform have the same need: they answer
questions about the operator's days and free times, and they have no
calendar either.

## Decision

A private job on the operator's computer writes the calendar as files into
a hidden folder of the notes vault every 15 minutes; the vault's file sync
carries them to the home server. Two readers in this repository read those
files, by the contract below:

1. The Home calendar tile, through a second source: the file. The setting
   `NUCLEUS_HOME_CALENDAR_FILE` names a full view `calendar.json`; its
   `status.json` is the file of that name in the same folder.
2. Agents of the external agent platform, through a read script with an
   instruction text (`calendar-feed/agent-skill/calendar/read.py` and
   `SKILL.md`), for one view folder that the agent's limits open.

### The file contract

One folder per view:

```
<vault>/.calendar/
    full/calendar.json
    full/status.json
    busy/calendar.json
    busy/status.json
```

`calendar.json` of the full view (invented data):

```json
{
  "version": 1,
  "view": "full",
  "writtenAt": "2026-12-09T21:15:02Z",
  "rangeStart": "2026-11-24T23:00:00Z",
  "rangeEnd": "2027-01-23T23:00:00Z",
  "timeZone": "Europe/Berlin",
  "lateAfterMinutes": 40,
  "oldAfterMinutes": 1440,
  "calendars": ["Work", "Home"],
  "events": [
    {
      "title": "Budget review", "calendar": "Work",
      "start": "2026-12-15T13:00:00Z", "end": "2026-12-15T13:45:00Z", "allDay": false,
      "location": "Room 3", "link": null, "reply": "accepted",
      "attendees": [{"name": "Ana Example", "email": "ana@example.com", "reply": "accepted"}]
    }
  ]
}
```

- `events` are the reader app's events unchanged (the fields of
  `CalendarEvent`).
- `rangeStart` and `rangeEnd` are instants: the start of the day 14 days
  back and the end of the day 45 days ahead, in the zone `timeZone` (an
  IANA name). The days a reader may show are those wholly inside
  `[rangeStart, rangeEnd)`.
- The busy view's `calendar.json` has the same header with
  `"view": "busy"` and without `calendars`; each event has only `start`,
  `end`, `allDay` and `tentative`. An agent that may only know when the
  operator is busy is given this folder.
- `status.json`, the same form in both folders:
  `{"version": 1, "triedAt": "<instant>", "ok": true, "reason": null}`.
  After a failed read on the operator's computer it says `"ok": false`
  with a `reason`, and the `calendar.json` files are left as they were.
- Each file is written under a temporary name and renamed, so a reader
  sees the old file or the new one.

### States

The same for every reader:

- The age is the reader's clock minus `writtenAt`.
- `fresh` while the age is at most `lateAfterMinutes`; `late` while it is
  at most `oldAfterMinutes`; `old` after that.
- `none` when `calendar.json` is missing, cannot be read or parsed, is
  larger than 16 MiB, has an unknown `version`, or its `view` is not the
  expected one. Also `none` when a field of the contract is missing or of
  the wrong type: a `timeZone` that is not a known zone name; minutes that
  are not a whole number from 0 to 4294967295; a `calendars` entry that is
  not a text; a full-view event that is not an object, or lacks a text
  `title`, a text `calendar` or a boolean `allDay`, or has a `location` or
  `link` that is not a text or null, a `reply` that is not one of
  `pending`, `accepted`, `declined`, `tentative` or null, or `attendees`
  that is not a list of objects (each with `name` and `email` text or null
  and a `reply` as above); `attendees` and the other optional fields may
  be left out; a busy-view event without a boolean `allDay` and
  `tentative`. Both readers apply the same rules. `none` is an answer, not
  an error: no events, and every day not delivered.
- A `writtenAt` in the future is reported as such and treated as `late`.
- When `status.json` has `ok: false` and a `triedAt` later than
  `writtenAt`, the reader also reports that time and the reason (the
  `problem`). With state `none` there is no `writtenAt`, and a failed try
  is always reported. A missing or unreadable `status.json`, or one with an
  unknown `version`, a `triedAt` that is not a time, an `ok` that is not a
  boolean or a `reason` that is not a text or null, adds nothing and does
  not change the state. An empty or blank `reason` is reported as "no
  reason given".

### Reader rules

A reader opens only the two named files of its one folder. It ignores every
other name there (conflict copies of the file sync, temporary files of the
writer), never lists the folder, never writes into it, and never copies it
elsewhere. It opens each file without following a symlink and without
blocking, and reads it only when it is a regular file: a symlink, a pipe
or any other kind of entry in place of `calendar.json` or `status.json` is
treated as a missing file. The agents' script also opens the view folder
itself without following a symlink and opens the two files relative to it,
so a symlink in place of the view folder gives state `none`. The vault walk already skips names that start with a dot, so the
files are not in the vault index, the search or the Home recent-notes list
(pinned by a test in `core/src/home/vault.rs`).

### The tile

`GET /api/home/calendar` answers from the file
when `NUCLEUS_HOME_CALENDAR_FILE` is set. When only
`NUCLEUS_HOME_CALENDAR_APP` is set, it runs the app as before. When both
are set, the file is used and the Home layout reports one note that names
the ignored setting (`notes` in the layout, shown on the tile). The
setting must name a file called `calendar.json`; when it names another
file, a warning is logged once when the settings are read, the layout reports a note that
says so, and the tile answers state `none` without opening any file (the
app is not used in its place).

The answer has the same `calendars`, `events` (sorted by start) and
`days` (the week, or the 42-day month grid, in the dashboard's zone) for
both sources, and says:

- `source`: `live` or `file`;
- for the file: `state`, `asOf` (the `writtenAt`), `writtenInFuture`,
  `rangeStart`, `rangeEnd` and `problem`;
- on each day `delivered`: always true for the live source; for the file,
  true only when the whole day, in the dashboard's zone, is inside
  `[rangeStart, rangeEnd)`. A day not delivered lists no events, and file
  events that touch no delivered day are left out.

The file is read again once the short result cache (2 seconds) has expired.
The tile shows one "as of" line with the time of `asOf` in the dashboard's
zone and the state: a plain line when `fresh`, a marked "calendar from
<time>" line when `late` or `old`, a line that says the time is in the
future, and "No calendar delivered" in place of the events for `none`.
With a `problem` it adds "The Mac could not read the calendar at <time>:
<reason>". A day not delivered is drawn hatched with the words "not
delivered", in the week and the month grid, never as an empty day.

### The agents' script

`read.py --dir <view folder> --from YYYY-MM-DD [--to YYYY-MM-DD]` (or
`--today`, `--days N`; at most 62 days per call; days in the file's
`timeZone`) prints one JSON object: `view`, `state`, `timeZone` (the
file's zone name, `null` for `none`), `asOf`, `ageMinutes`,
`writtenInFuture`, `rangeStart`, `rangeEnd`, `problem`, and
one entry per asked day with `date`, `delivered`, and either the events
that touch the day or `"note": "outside the delivered range"`. The view
is taken from the file and must match the folder's name (`full` or
`busy`). It exits 0 for every state; only wrong arguments are an error.
Python 3 with the standard library only. The instruction text tells the
agent to use only the script, what to say for each state, never to call a
day that is not delivered free, and, for the busy view, to say only busy
or free.

## Known limits

- Size caps: both readers read at most 64 KiB of `status.json` and 16 MiB
  of `calendar.json`, and treat a larger file as missing.
- A day is the span between two local midnights. In a zone whose clock
  changes at midnight, an event in a repeated hour (after the first
  midnight, while the clock shows the day before) falls on the next day.
  A date the zone skips altogether is handled differently by the two
  readers: the dashboard marks it not delivered, the script answers it as
  a delivered day of no length, without events. When only midnight is
  skipped, the day starts at the first valid local time after it: the
  script takes that time to the second, the dashboard searches by minute
  and takes the first valid whole minute. In a zone whose first valid time
  is not on a whole minute (`Africa/Monrovia` on 1972-01-07, first valid
  time 00:44:30) the two day starts differ by less than a minute.
- The script compares times to the microsecond (Python's precision); the
  dashboard to the nanosecond. Times that differ by less than a
  microsecond can compare differently.
- The script refuses a request that ends exactly on 9999-12-31. It does so
  before it opens the view folder, so this holds with any layout.

None of the limits below occurs with the real layout: a view folder of
mode 0700 and files of mode 0600, owned by the reading account, written by
the writer with UTC times and calendar dates.

- The script opens the view folder for reading. A folder the agent may
  pass through but not list (mode 0111) gives state `none` in the script;
  the dashboard reads it.
- The two readers differ on input outside the writer's schema: deep
  nesting in an unknown field; a status given as an array, or with a
  duplicate `ok` member; a bare `NaN` in an unknown field; ISO week dates
  such as `2026-W51-2T13:00:00Z`, which the script accepts only on Python
  3.11 and later (on 3.9 and 3.10 it refuses them, as the dashboard does);
  a zone given as a file-system alias such as `posix/UTC`.
- The script exits 1 with a traceback for an event title holding a lone
  surrogate on a requested day, written in the file as a single backslash
  escape inside the JSON string (`"\ud800"`; the string `"\\ud800"` is
  ordinary text, which the script prints), and for times whose UTC
  conversion leaves the year range (`0001-01-01T00:00:00+01:00`,
  `9999-12-31T23:59:59-01:00`).
- The script's deep-status test uses a payload larger than the status
  cap, so it does not test the catch for too deep a nesting.

## What stays

The live source on the operator's computer is unchanged: the reader app,
its setting and its behaviour. A dashboard there may keep using it.

## Outside this repository

- The job on the operator's computer that writes the files, its schedule
  and its own use of the reader app.
- The vault's file sync that carries the files to the home server.
- The external agent platform's limits: which view folder an agent may
  open, and where the skill's folder is mounted.

This repository contains no writer of the calendar files.
