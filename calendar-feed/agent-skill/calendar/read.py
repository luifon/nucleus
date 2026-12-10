#!/usr/bin/env python3
"""Read one view folder of the delivered calendar (ADR-054).

    read.py --dir <view folder> --from YYYY-MM-DD [--to YYYY-MM-DD]
    read.py --dir <view folder> --today [--days N]
    read.py --dir <view folder> --from YYYY-MM-DD --days N

Prints one JSON object on standard output: the file's state (fresh, late,
old or none), its time zone (timeZone, an IANA name), its time, the
delivered range, a failed read on the Mac newer than the file, and one
entry per asked day. Days are calendar days in the file's time zone; --from
and --to are both included. Every time in the answer is in UTC.

The script opens only calendar.json and status.json of the given folder,
and never through a symlink: a symlink in place of the folder or of a file
counts as missing. It never lists the folder, never writes, and exits 0 for
every state. Only
wrong arguments end with an error (exit status 2).

Python 3.9 or later, standard library only.
"""

import argparse
import json
import os
import re
import stat
import sys
from datetime import date, datetime, time, timedelta, timezone
from zoneinfo import ZoneInfo

VERSION = 1
VIEWS = ("full", "busy")
MAX_DAYS = 62
MAX_CALENDAR_BYTES = 16 * 1024 * 1024
MAX_STATUS_BYTES = 64 * 1024
BUSY_FIELDS = ("start", "end", "allDay", "tentative")
FULL_FIELDS = ("title", "calendar", "start", "end", "allDay", "location", "link", "reply")
PERSON_FIELDS = ("name", "email", "reply")
REPLIES = ("pending", "accepted", "declined", "tentative")
MAX_MINUTES = 2 ** 32 - 1
DAY = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}")
OUTSIDE = "outside the delivered range"
NO_DATA = "no calendar data available"


def open_folder(path):
    """A descriptor of the view folder, or None: missing, not a folder, or
    a symlink."""
    try:
        return os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError:
        return None


def read_capped(folder, name, limit):
    """The bytes of one named regular file in the open folder, or None:
    missing, unreadable, a symlink, not a regular file, or larger than
    limit."""
    if folder is None:
        return None
    try:
        # Non-blocking, so a pipe in the file's place cannot hold the open;
        # no-follow, so a symlink in the file's place is treated as missing.
        fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | getattr(os, "O_NONBLOCK", 0), dir_fd=folder)
    except OSError:
        return None
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_size > limit:
            return None
        chunks, size = [], 0
        while size <= limit:
            chunk = os.read(fd, min(1 << 20, limit + 1 - size))
            if not chunk:
                break
            chunks.append(chunk)
            size += len(chunk)
        return None if size > limit else b"".join(chunks)
    except OSError:
        return None
    finally:
        os.close(fd)


def read_json(folder, name, limit):
    data = read_capped(folder, name, limit)
    if data is None:
        return None
    try:
        return json.loads(data.decode("utf-8"))
    except (UnicodeDecodeError, ValueError, RecursionError):
        # RecursionError: nested deeper than the parser can follow.
        return None


def instant(value):
    """An aware datetime in UTC from an ISO 8601 text with an offset."""
    if not isinstance(value, str):
        raise ValueError("not a time")
    text = value[:-1] + "+00:00" if value.endswith(("Z", "z")) else value
    parsed = datetime.fromisoformat(text)
    if parsed.tzinfo is None:
        raise ValueError("a time without an offset")
    return parsed.astimezone(timezone.utc)


def text_of(moment):
    return moment.strftime("%Y-%m-%dT%H:%M:%SZ")


def is_int(value):
    """A whole number of minutes, as the dashboard's reader takes it (u32)."""
    return type(value) is int and 0 <= value <= MAX_MINUTES


def optional_text(value):
    return value is None or isinstance(value, str)


def optional_reply(value):
    return value is None or (isinstance(value, str) and value in REPLIES)


def full_event(event):
    """Whether a full-view event has the fields of the reader app's events
    with their types (the dashboard's reader refuses the file otherwise).
    The optional fields may be missing or null; attendees may be missing."""
    if not (isinstance(event.get("title"), str) and isinstance(event.get("calendar"), str)
            and isinstance(event.get("allDay"), bool)):
        return False
    if not (optional_text(event.get("location")) and optional_text(event.get("link"))
            and optional_reply(event.get("reply"))):
        return False
    attendees = event.get("attendees", [])
    return isinstance(attendees, list) and all(
        isinstance(person, dict) and optional_text(person.get("name"))
        and optional_text(person.get("email")) and optional_reply(person.get("reply"))
        for person in attendees
    )


def busy_event(event):
    return isinstance(event.get("allDay"), bool) and isinstance(event.get("tentative"), bool)


def shown_full(event):
    """A checked full-view event with only the contract's fields, as the
    dashboard shows it: other fields are not passed on, so a deeply nested
    unknown field cannot break the output."""
    shown = {name: event.get(name) for name in FULL_FIELDS}
    shown["attendees"] = [
        {name: person.get(name) for name in PERSON_FIELDS} for person in event.get("attendees", [])
    ]
    return shown


def parse_calendar(document, view):
    """The usable calendar file of the view, or None (state none)."""
    if not isinstance(document, dict):
        return None
    if not (type(document.get("version")) is int and document["version"] == VERSION):
        return None
    if document.get("view") != view:
        return None
    try:
        zone = ZoneInfo(document["timeZone"])
        calendar = {
            "writtenAt": instant(document["writtenAt"]),
            "rangeStart": instant(document["rangeStart"]),
            "rangeEnd": instant(document["rangeEnd"]),
            "zone": zone,
            "zoneName": document["timeZone"],
            "late": document["lateAfterMinutes"],
            "old": document["oldAfterMinutes"],
            "events": [],
        }
        if not (is_int(calendar["late"]) and is_int(calendar["old"])):
            return None
        events = document["events"]
        if not isinstance(events, list):
            return None
        for event in events:
            if not isinstance(event, dict):
                return None
            start, end = instant(event["start"]), instant(event["end"])
            if not (full_event(event) if view == "full" else busy_event(event)):
                return None
            shown = shown_full(event) if view == "full" else {name: event.get(name) for name in BUSY_FIELDS}
            calendar["events"].append((start, end, shown))
        if view == "full":
            calendars = document.get("calendars")
            if not (isinstance(calendars, list) and all(isinstance(name, str) for name in calendars)):
                return None
    except (KeyError, TypeError, ValueError, OSError):
        # OSError and ValueError cover an unknown or invalid zone name.
        return None
    calendar["events"].sort(key=lambda item: item[0])
    return calendar


def parse_status(document):
    if not isinstance(document, dict) or not (
        type(document.get("version")) is int and document["version"] == VERSION
    ):
        return None
    try:
        tried_at = instant(document["triedAt"])
    except (KeyError, ValueError):
        return None
    ok = document.get("ok")
    if not isinstance(ok, bool):
        return None
    reason = document.get("reason")
    if not optional_text(reason):
        # As in the dashboard's reader: a reason that is not a text or null
        # makes the status unusable.
        return None
    return {"triedAt": tried_at, "ok": ok, "reason": reason if reason and reason.strip() else None}


def state_of(calendar, now):
    """(state, age in minutes, written in the future)."""
    age = now - calendar["writtenAt"]
    minutes = int(age.total_seconds() // 60)
    if age < timedelta(0):
        return "late", minutes, True
    if age <= timedelta(minutes=calendar["late"]):
        return "fresh", minutes, False
    if age <= timedelta(minutes=calendar["old"]):
        return "late", minutes, False
    return "old", minutes, False


def day_bounds(day, zone):
    start = datetime.combine(day, time(0), tzinfo=zone).astimezone(timezone.utc)
    end = datetime.combine(day + timedelta(days=1), time(0), tzinfo=zone).astimezone(timezone.utc)
    return start, end


def answer(folder, view, first, count, now):
    """The answer for count days from first (None: today in the file's zone)."""
    # The two files are opened relative to the folder, so a symlink in the
    # folder's place is state none, as a symlink in a file's place is.
    descriptor = open_folder(folder)
    try:
        calendar = parse_calendar(read_json(descriptor, "calendar.json", MAX_CALENDAR_BYTES), view)
        status = parse_status(read_json(descriptor, "status.json", MAX_STATUS_BYTES))
    finally:
        if descriptor is not None:
            os.close(descriptor)
    zone = calendar["zone"] if calendar else None
    if first is None:
        first = now.astimezone(zone).date() if zone else now.astimezone().date()
    problem = None
    if status and not status["ok"] and (calendar is None or status["triedAt"] > calendar["writtenAt"]):
        problem = {"triedAt": text_of(status["triedAt"]), "reason": status["reason"] or "no reason given"}
    days = []
    for offset in range(count):
        day = first + timedelta(days=offset)
        entry = {"date": day.isoformat()}
        if calendar is None:
            entry.update(delivered=False, note=NO_DATA)
        else:
            try:
                start, end = day_bounds(day, zone)
            except OverflowError:
                # The first days of year 1 in a zone east of UTC begin before
                # the first time Python can hold; no range covers them.
                start, end = None, None
            if start is not None and start >= calendar["rangeStart"] and end <= calendar["rangeEnd"]:
                entry.update(delivered=True, events=[
                    shown for (from_, until, shown) in calendar["events"] if from_ < end and until > start
                ])
            else:
                entry.update(delivered=False, note=OUTSIDE)
        days.append(entry)
    if calendar is None:
        return {
            "view": view, "state": "none", "timeZone": None, "asOf": None, "ageMinutes": None,
            "writtenInFuture": False, "rangeStart": None, "rangeEnd": None,
            "problem": problem, "days": days,
        }
    state, age, future = state_of(calendar, now)
    return {
        "view": view, "state": state, "timeZone": calendar["zoneName"],
        "asOf": text_of(calendar["writtenAt"]), "ageMinutes": age,
        "writtenInFuture": future, "rangeStart": text_of(calendar["rangeStart"]),
        "rangeEnd": text_of(calendar["rangeEnd"]), "problem": problem, "days": days,
    }


def day_argument(text):
    # Only YYYY-MM-DD: newer Pythons' fromisoformat also takes 20261215.
    if DAY.fullmatch(text):
        try:
            return date.fromisoformat(text)
        except ValueError:
            pass
    raise argparse.ArgumentTypeError(f"not a day in the form YYYY-MM-DD: {text!r}")


def main(argv=None, now=None):
    parser = argparse.ArgumentParser(
        prog="read.py", description="Read one view folder of the delivered calendar.")
    parser.add_argument("--dir", required=True, help="the view folder (its name is full or busy)")
    when = parser.add_mutually_exclusive_group(required=True)
    when.add_argument("--from", dest="first", type=day_argument, help="the first day, YYYY-MM-DD")
    when.add_argument("--today", action="store_true", help="start today, in the file's time zone")
    parser.add_argument("--to", dest="last", type=day_argument, help="the last day, included (default: the first)")
    parser.add_argument("--days", type=int, help=f"the number of days, 1 to {MAX_DAYS}")
    args = parser.parse_args(argv)
    # Without a trailing slash, which would make the open follow a symlink.
    folder = os.path.normpath(args.dir)
    view = os.path.basename(folder)
    if view not in VIEWS:
        parser.error("--dir must be a view folder named full or busy")
    if args.last is not None and args.days is not None:
        parser.error("give --to or --days, not both")
    if args.last is not None and args.first is None:
        parser.error("--to needs --from")
    if args.days is not None:
        count = args.days
    elif args.last is not None:
        count = (args.last - args.first).days + 1
    else:
        count = 1
    if count < 1:
        parser.error("--to is before --from" if args.last is not None else "--days must be at least 1")
    if count > MAX_DAYS:
        parser.error(f"at most {MAX_DAYS} days per call")
    if args.first is not None:
        try:
            # The last day's end is the start of the day after it.
            args.first + timedelta(days=count)
        except OverflowError:
            parser.error(f"the days asked run past {date.max.isoformat()}, the last day that can be read")
    now = now or datetime.now(timezone.utc)
    result = answer(folder, view, args.first, count, now)
    json.dump(result, sys.stdout, ensure_ascii=False, indent=2)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
