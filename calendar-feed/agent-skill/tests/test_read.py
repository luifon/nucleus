"""Tests of the delivered calendar's read script (ADR-054).

Every test reads invented fixture files (tests/fixtures/) or copies of them
in a temporary folder, with a fixed clock. Nothing here reads a real vault.

Run: python3 -m unittest discover -s calendar-feed/agent-skill/tests
"""

import builtins
import contextlib
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
FIXTURES = os.path.join(HERE, "fixtures")
SCRIPT = os.path.join(os.path.dirname(HERE), "calendar", "read.py")
sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(SCRIPT))
import read  # noqa: E402

WRITTEN = datetime(2026, 12, 9, 21, 15, 2, tzinfo=timezone.utc)


def after(minutes):
    return WRITTEN + timedelta(minutes=minutes)


def stamp(moment):
    return moment.strftime("%Y-%m-%dT%H:%M:%SZ")


def fixture(view):
    """A fresh copy of a fixture's calendar.json."""
    with open(os.path.join(FIXTURES, view, "calendar.json"), encoding="utf-8") as handle:
        return json.load(handle)


class Folder:
    """A temporary copy of a fixture view folder, named full or busy."""

    def __init__(self, view):
        self.temp = tempfile.TemporaryDirectory()
        self.path = os.path.join(self.temp.name, view)
        shutil.copytree(os.path.join(FIXTURES, view), self.path)

    def load(self, name="calendar.json"):
        with open(os.path.join(self.path, name), encoding="utf-8") as handle:
            return json.load(handle)

    def save(self, value, name="calendar.json"):
        with open(os.path.join(self.path, name), "w", encoding="utf-8") as handle:
            if isinstance(value, str):
                handle.write(value)
            else:
                json.dump(value, handle)

    def close(self):
        self.temp.cleanup()


def run(folder, *args, now=None):
    """The parsed output of read.py with a fixed clock (default: 10 minutes
    after the fixtures were written)."""
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        code = read.main(["--dir", folder, *args], now=now or after(10))
    assert code == 0
    return json.loads(out.getvalue())


def arguments_error(*args):
    err = io.StringIO()
    with contextlib.redirect_stderr(err), contextlib.redirect_stdout(io.StringIO()):
        try:
            read.main(list(args), now=after(10))
        except SystemExit as exit:
            return exit.code, err.getvalue()
    raise AssertionError("no argument error")


class Cleanup(unittest.TestCase):
    def folder(self, view):
        folder = Folder(view)
        self.addCleanup(folder.close)
        return folder


class States(Cleanup):
    def test_fresh_late_and_old_by_age(self):
        full = os.path.join(FIXTURES, "full")
        for minutes, state in [(0, "fresh"), (40, "fresh"), (41, "late"), (120, "late"),
                               (1440, "late"), (1441, "old"), (2 * 1440, "old")]:
            result = run(full, "--from", "2026-12-15", now=after(minutes))
            self.assertEqual(result["state"], state, minutes)
            self.assertEqual(result["ageMinutes"], minutes)
            self.assertFalse(result["writtenInFuture"])
            self.assertEqual(result["asOf"], "2026-12-09T21:15:02Z")
            self.assertEqual(result["view"], "full")
            self.assertEqual(result["timeZone"], "Etc/GMT+3")
            self.assertEqual(result["rangeStart"], "2026-11-25T03:00:00Z")
            self.assertEqual(result["rangeEnd"], "2027-01-24T03:00:00Z")
            self.assertIsNone(result["problem"])

    def test_a_written_at_in_the_future_is_reported_and_late(self):
        result = run(os.path.join(FIXTURES, "full"), "--from", "2026-12-15", now=after(-60))
        self.assertEqual(result["state"], "late")
        self.assertTrue(result["writtenInFuture"])
        self.assertEqual(result["ageMinutes"], -60)

    def test_unusable_files_are_state_none_with_every_day_undelivered(self):
        folder = self.folder("full")
        cases = {
            "unparsable": "{\"version\": 1,",
            "unknown version": dict(folder.load(), version=2),
            "a boolean version": dict(folder.load(), version=True),
            "unknown zone": dict(folder.load(), timeZone="Example/Nowhere"),
            "no writtenAt": {k: v for k, v in folder.load().items() if k != "writtenAt"},
        }
        for name, value in cases.items():
            folder.save(value)
            result = run(folder.path, "--from", "2026-12-15", "--to", "2026-12-16")
            self.assertEqual(result["state"], "none", name)
            self.assertIsNone(result["asOf"])
            self.assertIsNone(result["timeZone"])
            self.assertEqual([day["delivered"] for day in result["days"]], [False, False])
            self.assertNotIn("events", result["days"][0])
        os.remove(os.path.join(folder.path, "calendar.json"))
        result = run(folder.path, "--from", "2026-12-15")
        self.assertEqual(result["state"], "none")
        self.assertEqual(result["days"][0]["note"], "no calendar data available")

    def test_a_wrongly_typed_event_or_calendar_list_is_state_none(self):
        # The same cases make the dashboard's reader refuse the file.
        def changed(change):
            document = fixture("full")
            change(document["events"][0])
            return document

        def person(field, value):
            return lambda event: event["attendees"][0].update({field: value})

        folder = self.folder("full")
        cases = {
            "no title": lambda event: event.pop("title"),
            "a number title": lambda event: event.update(title=3),
            "no calendar": lambda event: event.pop("calendar"),
            "a list calendar": lambda event: event.update(calendar=["Work"]),
            "no allDay": lambda event: event.pop("allDay"),
            "a text allDay": lambda event: event.update(allDay="false"),
            "a number location": lambda event: event.update(location=3),
            "an object link": lambda event: event.update(link={"href": "https://example.com"}),
            "an unknown reply": lambda event: event.update(reply="maybe"),
            "a boolean reply": lambda event: event.update(reply=True),
            "null attendees": lambda event: event.update(attendees=None),
            "an object attendees": lambda event: event.update(attendees={}),
            "a text attendee": lambda event: event.update(attendees=["Ana Example"]),
            "an array attendee": lambda event: event.update(attendees=[["Ana Example", None, None]]),
            "a number attendee name": person("name", 3),
            "a list attendee email": person("email", ["ana@example.com"]),
            "an unknown attendee reply": person("reply", "maybe"),
        }
        for name, change in cases.items():
            folder.save(changed(change))
            self.assertEqual(run(folder.path, "--from", "2026-12-15")["state"], "none", name)
        document = fixture("full")
        document["events"][0] = ["Array", "Work", "2026-12-15T13:00:00Z", "2026-12-15T13:45:00Z", False,
                                 None, [], None, None]
        folder.save(document)
        self.assertEqual(run(folder.path, "--from", "2026-12-15")["state"], "none", "an array event")
        folder.save(dict(fixture("full"), timeZone=3))
        self.assertEqual(run(folder.path, "--from", "2026-12-15")["state"], "none", "a number zone")
        folder.save(dict(fixture("full"), calendars=["Work", 3]))
        self.assertEqual(run(folder.path, "--from", "2026-12-15")["state"], "none", "a number calendar name")
        folder.save(dict(fixture("full"), lateAfterMinutes=2 ** 32))
        self.assertEqual(run(folder.path, "--from", "2026-12-15")["state"], "none", "minutes beyond u32")
        # Missing or null optional fields are accepted, as in the dashboard.
        def optional(event):
            for field in ["location", "link", "reply", "attendees"]:
                event.pop(field)
        for change in [optional, lambda event: event.update(location=None, link=None, reply=None),
                       person("name", None), lambda event: event["attendees"][0].pop("reply")]:
            folder.save(changed(change))
            self.assertEqual(run(folder.path, "--from", "2026-12-15")["state"], "fresh")

    def test_a_busy_event_without_boolean_flags_is_state_none(self):
        folder = self.folder("busy")
        for name, change in {
            "no allDay": lambda event: event.pop("allDay"),
            "a text allDay": lambda event: event.update(allDay="true"),
            "no tentative": lambda event: event.pop("tentative"),
            "a null tentative": lambda event: event.update(tentative=None),
            "a number tentative": lambda event: event.update(tentative=1),
        }.items():
            value = fixture("busy")
            change(value["events"][0])
            folder.save(value)
            self.assertEqual(run(folder.path, "--from", "2026-12-15")["state"], "none", name)

    def test_a_deeply_nested_document_is_unusable_not_a_traceback(self):
        folder = self.folder("full")
        deep = "[" * 100000 + "]" * 100000
        folder.save(deep)
        result = run(folder.path, "--from", "2026-12-15")
        self.assertEqual(result["state"], "none")
        # A deep status beside a usable calendar leaves the answer intact.
        folder.save(fixture("full"))
        folder.save(deep, "status.json")
        result = run(folder.path, "--from", "2026-12-15")
        self.assertEqual(result["state"], "fresh")
        self.assertIsNone(result["problem"])
        # A deep unknown field that the parser can follow is not passed on,
        # so the output cannot fail on it.
        document = fixture("full")
        document["events"][0]["extra"] = json.loads("[" * 1500 + "]" * 1500)
        document["events"][0]["attendees"][0]["extra"] = json.loads("[" * 1500 + "]" * 1500)
        folder.save(json.dumps(document))  # json.dumps: the C encoder takes this depth
        events = run(folder.path, "--from", "2026-12-15")["days"][0]["events"]
        budget = [event for event in events if event["title"] == "Budget review"][0]
        self.assertNotIn("extra", budget)
        self.assertEqual(budget["attendees"], [{"name": "Ana Example", "email": "ana@example.com",
                                                "reply": "accepted"}])
        self.assertEqual(sorted(budget), ["allDay", "attendees", "calendar", "end", "link", "location",
                                          "reply", "start", "title"])

    def test_a_file_larger_than_16_mib_is_state_none(self):
        folder = self.folder("full")
        with open(os.path.join(folder.path, "calendar.json"), "r+b") as handle:
            handle.truncate(read.MAX_CALENDAR_BYTES + 1)
        self.assertEqual(run(folder.path, "--from", "2026-12-15")["state"], "none")

    def test_a_view_that_does_not_match_the_folder_is_state_none(self):
        folder = self.folder("full")
        busy = Folder("busy")
        self.addCleanup(busy.close)
        folder.save(busy.load())
        result = run(folder.path, "--from", "2026-12-15")
        self.assertEqual((result["view"], result["state"]), ("full", "none"))
        busy.save(dict(busy.load(), view="full"))
        self.assertEqual(run(busy.path, "--from", "2026-12-15")["state"], "none")


class Problem(Cleanup):
    def test_a_failed_try_newer_than_the_file_is_reported(self):
        folder = self.folder("full")
        reason = "calendar access was refused"
        folder.save({"version": 1, "triedAt": stamp(after(30)), "ok": False, "reason": reason}, "status.json")
        result = run(folder.path, "--from", "2026-12-15", now=after(45))
        self.assertEqual(result["problem"], {"triedAt": stamp(after(30)), "reason": reason})
        self.assertEqual(result["state"], "late")

    def test_an_older_failed_try_a_success_or_no_status_adds_nothing(self):
        folder = self.folder("full")
        for status in [
            {"version": 1, "triedAt": stamp(after(-30)), "ok": False, "reason": "old failure"},
            {"version": 1, "triedAt": stamp(after(30)), "ok": True, "reason": None},
            {"version": 2, "triedAt": stamp(after(30)), "ok": False, "reason": "unknown version"},
            {"version": 1, "triedAt": stamp(after(30)), "ok": False, "reason": 3},
            {"version": 1, "triedAt": stamp(after(30)), "ok": "false", "reason": "a text ok"},
            "not json",
        ]:
            folder.save(status, "status.json")
            result = run(folder.path, "--from", "2026-12-15")
            self.assertIsNone(result["problem"], status)
            self.assertEqual(result["state"], "fresh")
        os.remove(os.path.join(folder.path, "status.json"))
        result = run(folder.path, "--from", "2026-12-15")
        self.assertIsNone(result["problem"])
        self.assertEqual(result["state"], "fresh")

    def test_a_failed_try_without_a_usable_file_is_reported(self):
        folder = self.folder("full")
        os.remove(os.path.join(folder.path, "calendar.json"))
        folder.save({"version": 1, "triedAt": stamp(after(5)), "ok": False, "reason": None}, "status.json")
        result = run(folder.path, "--from", "2026-12-15")
        self.assertEqual(result["state"], "none")
        self.assertEqual(result["problem"]["reason"], "no reason given")
        folder.save({"version": 1, "triedAt": stamp(after(5)), "ok": False, "reason": "  "}, "status.json")
        self.assertEqual(run(folder.path, "--from", "2026-12-15")["problem"]["reason"], "no reason given")


class Days(Cleanup):
    def test_events_touching_each_day_sorted_by_start(self):
        result = run(os.path.join(FIXTURES, "full"), "--from", "2026-12-14", "--to", "2026-12-16")
        titles = [[event["title"] for event in day["events"]] for day in result["days"]]
        # Days run midnight to midnight in the file's zone (UTC-3).
        self.assertEqual(titles, [["Late call"], ["Late call", "Planning", "Budget review"], ["Day off"]])
        self.assertTrue(all(day["delivered"] for day in result["days"]))
        budget = result["days"][1]["events"][2]
        self.assertEqual(budget["attendees"][0]["name"], "Ana Example")
        self.assertEqual(budget["location"], "Room 3")

    def test_days_outside_the_range_are_not_delivered(self):
        result = run(os.path.join(FIXTURES, "full"), "--from", "2026-11-24", "--to", "2026-11-25")
        before, first = result["days"]
        self.assertEqual(before, {"date": "2026-11-24", "delivered": False, "note": "outside the delivered range"})
        self.assertTrue(first["delivered"])
        self.assertEqual([event["title"] for event in first["events"]], ["Edge of the range"])
        result = run(os.path.join(FIXTURES, "full"), "--from", "2027-01-23", "--days", "2")
        self.assertEqual([day["delivered"] for day in result["days"]], [True, False])

    def test_a_day_partly_outside_the_range_is_not_delivered(self):
        folder = self.folder("full")
        folder.save(dict(folder.load(), rangeStart="2026-11-25T12:00:00Z"))
        result = run(folder.path, "--from", "2026-11-25", "--to", "2026-11-26")
        self.assertEqual(result["days"][0]["delivered"], False)
        self.assertEqual(result["days"][0]["note"], "outside the delivered range")
        self.assertNotIn("events", result["days"][0])
        self.assertTrue(result["days"][1]["delivered"])

    def test_the_busy_view_has_only_times(self):
        result = run(os.path.join(FIXTURES, "busy"), "--from", "2026-12-15")
        self.assertEqual(result["view"], "busy")
        self.assertEqual(result["timeZone"], "Etc/GMT+3")
        events = result["days"][0]["events"]
        self.assertEqual(len(events), 3)
        for event in events:
            self.assertEqual(sorted(event), ["allDay", "end", "start", "tentative"])
        self.assertTrue(events[0]["tentative"])

    def test_extra_fields_of_a_busy_event_are_not_passed_on(self):
        folder = self.folder("busy")
        document = folder.load()
        document["events"][0]["title"] = "Should never be shown"
        folder.save(document)
        output = json.dumps(run(folder.path, "--from", "2026-12-15"))
        self.assertNotIn("Should never be shown", output)

    def test_today_and_days_use_the_file_zone(self):
        # 01:00 UTC on 2026-12-10 is still 2026-12-09 in UTC-3.
        result = run(os.path.join(FIXTURES, "full"), "--today", "--days", "2",
                     now=datetime(2026, 12, 10, 1, 0, tzinfo=timezone.utc))
        self.assertEqual([day["date"] for day in result["days"]], ["2026-12-09", "2026-12-10"])


class Arguments(unittest.TestCase):
    def test_at_most_62_days(self):
        full = os.path.join(FIXTURES, "full")
        self.assertEqual(len(run(full, "--from", "2026-12-01", "--to", "2027-01-31")["days"]), 62)
        self.assertEqual(len(run(full, "--today", "--days", "62")["days"]), 62)
        code, message = arguments_error("--dir", full, "--from", "2026-12-01", "--to", "2027-02-01")
        self.assertEqual(code, 2)
        self.assertIn("at most 62 days", message)
        code, _ = arguments_error("--dir", full, "--today", "--days", "63")
        self.assertEqual(code, 2)

    def test_wrong_arguments_are_errors(self):
        full = os.path.join(FIXTURES, "full")
        for args in [
            ["--dir", full],
            ["--dir", full, "--from", "15/12/2026"],
            ["--dir", full, "--from", "2026-12-16", "--to", "2026-12-15"],
            ["--dir", full, "--from", "2026-12-15", "--to", "2026-12-16", "--days", "2"],
            ["--dir", full, "--today", "--to", "2026-12-16"],
            ["--dir", full, "--today", "--days", "0"],
            ["--dir", FIXTURES, "--today"],
        ]:
            self.assertEqual(arguments_error(*args)[0], 2, args)

    def test_only_the_form_yyyy_mm_dd_is_a_day(self):
        full = os.path.join(FIXTURES, "full")
        for text in ["20261215", "2026-W51-2", "2026-349", "2026-12-15T00:00", "2026-12-1", "２０２６-12-15",
                     "2026-02-30"]:
            code, message = arguments_error("--dir", full, "--from", text)
            self.assertEqual(code, 2, text)
            self.assertIn("YYYY-MM-DD", message, text)
            self.assertEqual(arguments_error("--dir", full, "--from", "2026-12-14", "--to", text)[0], 2, text)

    def test_days_past_the_largest_date_are_refused(self):
        full = os.path.join(FIXTURES, "full")
        for args in [["--from", "9999-12-31"], ["--from", "9999-12-30", "--days", "2"],
                     ["--from", "9999-12-01", "--to", "9999-12-31"]]:
            code, message = arguments_error("--dir", full, *args)
            self.assertEqual(code, 2, args)
            self.assertIn("9999-12-31", message, args)
        # The day before the largest date can be asked: its end exists.
        result = run(full, "--from", "9999-12-30")
        self.assertEqual(result["days"], [{"date": "9999-12-30", "delivered": False,
                                           "note": "outside the delivered range"}])

    def test_the_first_day_of_year_1_east_of_utc_is_not_delivered(self):
        with tempfile.TemporaryDirectory() as temp:
            folder = os.path.join(temp, "full")
            shutil.copytree(os.path.join(FIXTURES, "full"), folder)
            with open(os.path.join(folder, "calendar.json"), "w", encoding="utf-8") as handle:
                json.dump(dict(fixture("full"), timeZone="Etc/GMT-3"), handle)
            result = run(folder, "--from", "0001-01-01", "--days", "2")
            self.assertEqual([day["delivered"] for day in result["days"]], [False, False])

    def test_the_script_exits_0_for_state_none(self):
        with tempfile.TemporaryDirectory() as temp:
            folder = os.path.join(temp, "full")
            os.mkdir(folder)
            done = subprocess.run([sys.executable, "-I", SCRIPT, "--dir", folder, "--today"],
                                  capture_output=True, text=True, check=False)
            self.assertEqual(done.returncode, 0, done.stderr)
            self.assertEqual(json.loads(done.stdout)["state"], "none")


class OnlyTheTwoFiles(Cleanup):
    def test_other_files_in_the_folder_do_not_change_the_answer(self):
        folder = self.folder("full")
        before = run(folder.path, "--from", "2026-12-14", "--days", "3")
        copy = folder.load()
        copy["events"] = []
        folder.save(copy, "calendar.sync-conflict-20261209-211500-ABCDEFG.json")
        folder.save(copy, ".calendar.json.tmp-1234")
        folder.save({"version": 1, "triedAt": stamp(after(5)), "ok": False, "reason": "copy"},
                    "status.sync-conflict-20261209-211500-ABCDEFG.json")
        self.assertEqual(run(folder.path, "--from", "2026-12-14", "--days", "3"), before)

    def test_every_other_file_unreadable_and_no_listing(self):
        folder = self.folder("full")
        for name in ["calendar.sync-conflict-1.json", ".calendar.json.tmp", "notes.md"]:
            folder.save("{}", name)
            os.chmod(os.path.join(folder.path, name), 0)
        opened = []
        real_open = os.open

        def recording_open(path, *args, **kwargs):
            opened.append(os.path.basename(path))
            return real_open(path, *args, **kwargs)

        def refused(*_args, **_kwargs):
            raise AssertionError("the folder was listed or a file was opened another way")

        with mock.patch.object(read.os, "open", recording_open), \
                mock.patch.object(read.os, "listdir", refused), \
                mock.patch.object(read.os, "scandir", refused), \
                mock.patch.object(builtins, "open", refused):
            result = run(folder.path, "--from", "2026-12-15")
        self.assertEqual(result["state"], "fresh")
        # The folder itself, then the two files relative to it.
        self.assertEqual(sorted(opened), ["calendar.json", "full", "status.json"])

    def test_a_symlinked_file_is_treated_as_missing(self):
        folder = self.folder("full")
        elsewhere = self.folder("full")
        failed = {"version": 1, "triedAt": stamp(after(5)), "ok": False, "reason": "linked"}
        elsewhere.save(failed, "status.json")
        for name in ["calendar.json", "status.json"]:
            os.remove(os.path.join(folder.path, name))
            os.symlink(os.path.join(elsewhere.path, name), os.path.join(folder.path, name))
        result = run(folder.path, "--from", "2026-12-15")
        self.assertEqual(result["state"], "none")
        self.assertIsNone(result["problem"], "a symlinked status.json is not read")
        # A real calendar.json beside a symlinked status.json.
        os.remove(os.path.join(folder.path, "calendar.json"))
        shutil.copy(os.path.join(FIXTURES, "full", "calendar.json"), folder.path)
        result = run(folder.path, "--from", "2026-12-15")
        self.assertEqual(result["state"], "fresh")
        self.assertIsNone(result["problem"])

    def test_a_symlinked_view_folder_is_state_none(self):
        with tempfile.TemporaryDirectory() as temp:
            link = os.path.join(temp, "full")
            os.symlink(os.path.join(FIXTURES, "full"), link)
            for path in [link, link + "/", link + "/."]:
                result = run(path, "--from", "2026-12-15")
                self.assertEqual(result["state"], "none", path)
                self.assertEqual(result["view"], "full")

    def test_a_fifo_in_place_of_a_file_is_refused_without_hanging(self):
        with tempfile.TemporaryDirectory() as temp:
            folder = os.path.join(temp, "full")
            os.mkdir(folder)
            os.mkfifo(os.path.join(folder, "calendar.json"))
            os.mkfifo(os.path.join(folder, "status.json"))
            done = subprocess.run([sys.executable, "-I", SCRIPT, "--dir", folder, "--from", "2026-12-15"],
                                  capture_output=True, text=True, check=False, timeout=30)
            self.assertEqual(done.returncode, 0, done.stderr)
            result = json.loads(done.stdout)
            self.assertEqual(result["state"], "none")
            self.assertIsNone(result["problem"])

    def test_the_script_writes_nothing(self):
        folder = self.folder("full")
        before = sorted(os.listdir(folder.path))
        os.chmod(folder.path, 0o500)
        self.addCleanup(os.chmod, folder.path, 0o700)
        done = subprocess.run([sys.executable, "-I", SCRIPT, "--dir", folder.path, "--from", "2026-12-15"],
                              capture_output=True, text=True, check=False)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(sorted(os.listdir(folder.path)), before)


if __name__ == "__main__":
    unittest.main()
