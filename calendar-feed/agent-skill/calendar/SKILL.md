---
name: calendar
description: "Read the operator's calendar (his days, his week, when he is free) with the calendar read script. Use when he asks what he has on a day or a week, when he is free, or to find a time for a meeting, an interview or a study slot."
---

# calendar

The operator's calendar arrives as files in one view folder: a copy written
on his computer every 15 minutes and carried here by file sync. Your limits
give you the path of that folder (its name is `full` or `busy`) and of this
skill's folder; below they are `<view folder>` and `<skill folder>`.

Read the calendar only with the script `<skill folder>/read.py`. Never open,
list or search the view folder or any other file under the hidden calendar
folder yourself, never write there, and never copy events into notes, files
or messages beyond the answer to the request in front of you.

# When to invoke

- He asks what he has on a day, this week, next week, or on given dates.
- He asks when he is free, or for a time for a call, a meeting, an
  interview or a study slot.
- Another task needs to know whether he is busy at a time.

# Steps

## Read

```bash
python3 <skill folder>/read.py --dir <view folder> --from 2026-12-15 --to 2026-12-19
python3 <skill folder>/read.py --dir <view folder> --today              # today only
python3 <skill folder>/read.py --dir <view folder> --today --days 7     # a week from today
```

Days are calendar days in the calendar's own time zone (`timeZone` in the
answer), both ends included, at most 62 days per call. That zone can differ
from the zone of the machine you run on: never take "today" from your own
clock. Resolve "today", "tomorrow", "Saturday" or "next week" to dates in
`timeZone`: `--today` already starts at today in that zone (for tomorrow,
ask `--today --days 2` and use the second day); for other dates, read
`timeZone` from an answer first and work out the dates in it. The script
prints one JSON object and exits 0 whatever the state. Exit 2 means the
arguments were wrong (fix them; do not retry the same call). Any other
failure (exit 1 with a traceback, for example) means the script could not
read the calendar file: report it as a calendar problem, and do not retry
with other arguments.

## The answer

| Field | Meaning |
|---|---|
| `state` | `fresh`, `late`, `old` or `none` (see below) |
| `timeZone` | the calendar's time zone, an IANA name such as `Europe/Berlin`; `null` for `none` |
| `asOf` | when the calendar was copied on his computer (UTC) |
| `ageMinutes`, `writtenInFuture` | how old that copy is; a time in the future is reported as `late` |
| `rangeStart`, `rangeEnd` | the delivered range (about 14 days back to 45 days ahead) |
| `problem` | `null`, or `triedAt` and `reason` of a later failed read on his computer |
| `days` | one entry per asked day: `date`, `delivered`, and `events` or a `note` |

Each event has `start` and `end`, `allDay`, and in the full view also
`title`, `calendar`, `location`, `link`, `reply` (his answer) and
`attendees`. `asOf`, `rangeStart`, `rangeEnd` and `triedAt` are in UTC.
Each event's `start` and `end` are as the file gives them: UTC for files
from the writer; a time with another offset must be converted with its own
offset. Convert every time to `timeZone` before you give it to him, and
name days and weekdays as they fall in `timeZone`. With state `none` there
is no zone: give a `triedAt` in UTC and say so.

## What to say

- `fresh`: answer plainly.
- `late` or `old`: answer, and say "calendar as of <time>" with the time of
  `asOf` in `timeZone`.
- `none`: say that no calendar data is available. Do not guess, and do not
  answer from memory or from an earlier reading.
- `problem` present: also say that the Mac could not read the calendar at
  `triedAt` (in `timeZone`), with the reason. When `timeZone` is `null`
  (state `none`), give `triedAt` in UTC and say so.
- A day with `"note": "outside the delivered range"` (`delivered: false`):
  say that day is not delivered. Never call it free.
- A day with `"events": []` and `delivered: true` is free.

## The busy view

A `busy` folder has no titles, places or people: each event has only
`start`, `end`, `allDay` and `tentative`. Say only when he is busy or free
(and that a time is only tentatively busy). Never guess what an event is.

# Failure modes

- **Argument error** (exit 2): a date not in `YYYY-MM-DD` (`20261215` is
  refused too), `--to` before `--from`, `--to` with `--days`, more than 62
  days, or days past 9999-12-31. Fix the call; split
  a longer period into several calls.
- **State `none`**: the file is missing, unreadable, of an unknown version
  or of the other view. Say no calendar data is available; do not look at
  the folder to find out why, and do not read any other file instead.
- **A free day that is not delivered**: a day outside the delivered range
  has no events because it was not copied, not because he is free. Say so.
- **Old data**: a `late` or `old` calendar can miss changes since `asOf`.
  Say "calendar as of <time>" every time, also when the day looks free.
- **Tempting files beside the calendar** (conflict copies, temporary
  files): never read them; the script ignores them on purpose.
