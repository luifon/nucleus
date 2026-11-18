"""Tests of the homelab network watchdog.

The watchdog runs against a fake nmcli executable (tests/fake_nmcli.py, its
state in a temporary JSON file), fake probes and a fake clock. Nothing here
runs the real nmcli, opens a socket to the internet or changes a network.

Run: python3 -m unittest discover -s tools/netwatch/tests -t tools/netwatch
"""

import contextlib
import inspect
import io
import json
import os
import socket
import stat
import struct
import sys
import tempfile
import unittest
from datetime import datetime, timezone

HERE = os.path.dirname(os.path.abspath(__file__))
# NETWATCH_MODULE_DIR lets the tests run against another copy of the module
# (used to show that each new test fails on the code before its fix).
sys.path.insert(0, os.environ.get("NETWATCH_MODULE_DIR") or os.path.dirname(HERE))
import netwatch  # noqa: E402

HOSTS = ["a.example", "b.example", "c.example"]
WLAN, ETH = "wlp5s0", "enp6s0"
MAIN = {"name": "Home: 5G", "uuid": "u-main", "type": netwatch.WIFI, "priority": 10}
FALL = {"name": "Phone", "uuid": "u-fall", "type": netwatch.WIFI, "priority": 0}
WIRED = {"name": "Wired", "uuid": "u-wired", "type": netwatch.ETHERNET, "priority": 20}


class FakeClock:
    def __init__(self):
        self.t = 1000.0

    def __call__(self):
        return self.t

    def sleep(self, s):
        self.t += s


class FakeProber:
    """Health per connection uuid: the set of hosts that fail through it
    ("all" or a list). The connection on a device is read from the fake
    nmcli state, so a probe "goes through" whatever is up there."""

    def __init__(self, state_path):
        self.state_path = state_path
        self.down = {}  # uuid -> set of failing hosts
        self.calls = []

    def fail(self, uuid, hosts="all"):
        self.down[uuid] = set(HOSTS if hosts == "all" else hosts)

    def heal(self, uuid):
        self.down.pop(uuid, None)

    def check(self, device, servers, hosts, required):
        with open(self.state_path) as f:
            st = json.load(f)
        conn = next((c for c in st["conns"] if c.get("device") == device and c.get("state") == "activated"), None)
        self.calls.append((device, conn["uuid"] if conn else None, tuple(servers)))
        if conn is None or not servers:
            return netwatch.CheckResult(False, 0, len(hosts))
        failing = self.down.get(conn["uuid"], set())
        passed = sum(1 for h in hosts if h not in failing)
        return netwatch.CheckResult(passed >= required, passed, len(hosts))


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="netwatch-test.")
        self.dir = self.tmp.name
        self.state_path = os.path.join(self.dir, "nm.json")
        self.log_path = os.path.join(self.dir, "events.jsonl")
        self.nmcli = os.path.join(self.dir, "nmcli")
        with open(self.nmcli, "w") as f:
            f.write(
                "#!/bin/sh\n"
                f"FAKE_NM_STATE='{self.state_path}' exec {sys.executable} -I -S '{HERE}/fake_nmcli.py' \"$@\"\n"
            )
        os.chmod(self.nmcli, 0o755)
        self.clock = FakeClock()
        self.prober = FakeProber(self.state_path)

    def tearDown(self):
        self.tmp.cleanup()

    def write_state(self, conns, devices=None, up_fails=()):
        st = {
            "devices": devices or {WLAN: netwatch.WIFI},
            "conns": [dict(c) for c in conns],
            "dns": {WLAN: ["192.0.2.53"], ETH: ["192.0.2.54"]},
            "up_fails": list(up_fails),
            "metrics": {},
            "next_path": 10,
        }
        with open(self.state_path, "w") as f:
            json.dump(st, f)

    def state(self):
        with open(self.state_path) as f:
            return json.load(f)

    def active_uuid(self, dev=WLAN):
        return next((c["uuid"] for c in self.state()["conns"] if c.get("device") == dev), None)

    def calls(self):
        p = self.state_path + ".calls"
        if not os.path.exists(p):
            return []
        with open(p) as f:
            return [json.loads(l) for l in f]

    def up_calls(self):
        return [c[-1] for c in self.calls() if "up" in c and "connection" in c]

    def events(self, kind=None):
        if not os.path.exists(self.log_path):
            return []
        with open(self.log_path) as f:
            ev = [json.loads(l) for l in f]
        return [e for e in ev if kind is None or e["event"] == kind]

    def watchdog(self, state=None, nm=None, **over):
        raw = {"hosts": HOSTS, "nmcli": self.nmcli}
        if "log_path" in netwatch.DEFAULTS:  # the module before the fix round
            raw["log_path"] = self.log_path
        raw.update(over)
        cfg = netwatch.config_from_dict(raw)
        nm = nm or netwatch.NM(cfg.nmcli, cfg.nmcli_timeout, cfg.connect_wait)
        log = netwatch.EventLog(self.log_path, wall=lambda: datetime(2026, 11, 12, 12, 0, tzinfo=timezone.utc))
        kw = {}
        if state is not None:
            kw["state"] = netwatch.StateFile(state)
        if "state" in inspect.signature(netwatch.Watchdog).parameters and "state" not in kw:
            kw["state"] = None
        return netwatch.Watchdog(cfg, nm, self.prober, log, clock=self.clock, sleep=self.clock.sleep, **kw)

    def run_ticks(self, wd, n):
        for _ in range(n):
            wd.tick()
            self.clock.sleep(wd.cfg.interval)

    def one_link_home(self, up_fails=()):
        main = dict(MAIN, device=WLAN, state="activated", active_path="/ac/1")
        self.write_state([main, FALL], up_fails=up_fails)


class OneLink(Base):
    def test_switch_after_three_failures(self):
        self.one_link_home()
        wd = self.watchdog()
        self.prober.fail("u-main")
        self.run_ticks(wd, 2)
        self.assertEqual(self.up_calls(), [], "no switch before the third failure")
        self.assertEqual(self.events("switch"), [])
        self.run_ticks(wd, 1)
        self.assertEqual(self.up_calls(), ["u-fall"])
        self.assertEqual(self.active_uuid(), "u-fall")
        sw = self.events("switch")
        self.assertEqual(len(sw), 1)
        self.assertEqual(sw[0]["reason"], "failover")
        self.assertEqual(sw[0]["from"]["uuid"], "u-main")
        self.assertEqual(sw[0]["to"]["uuid"], "u-fall")
        self.assertEqual(sw[0]["mode"], "connection")
        self.assertTrue(sw[0]["ok"])
        self.assertTrue(sw[0]["restored"])
        self.assertEqual(sw[0]["failures"], 3)
        self.assertEqual(sw[0]["v"], 1)
        self.assertEqual(sw[0]["ts"], "2026-11-12T12:00:00Z")
        # No metric changes with one link.
        self.assertEqual(self.state()["metrics"], {})

    def test_no_switch_when_one_host_is_down(self):
        self.one_link_home()
        wd = self.watchdog()
        self.prober.fail("u-main", ["b.example"])
        self.run_ticks(wd, 10)
        self.assertEqual(self.up_calls(), [])
        self.assertEqual(self.events("switch"), [])

    def test_two_hosts_down_is_a_failure(self):
        self.one_link_home()
        wd = self.watchdog()
        self.prober.fail("u-main", ["a.example", "b.example"])
        self.run_ticks(wd, 3)
        self.assertEqual(self.up_calls(), ["u-fall"])

    def test_a_pass_resets_the_count(self):
        self.one_link_home()
        wd = self.watchdog()
        for healthy in (False, False, True, False, False, True, False, False):
            if healthy:
                self.prober.heal("u-main")
            else:
                self.prober.fail("u-main")
            self.run_ticks(wd, 1)
        self.assertEqual(self.up_calls(), [])

    def test_probes_use_the_device_and_its_dns(self):
        self.one_link_home()
        wd = self.watchdog()
        self.run_ticks(wd, 1)
        self.assertEqual(self.prober.calls[0], (WLAN, "u-main", ("192.0.2.53",)))

    def test_every_network_dead_backs_off_with_one_report(self):
        # H3: main and fallback both dead for an hour. One full cycle (the
        # fallback, then a reconnect of main), then rest on main and wait
        # 5, 10, 20 min... between cycles. One all_down line, no
        # restored:false switch lines, no flapping.
        self.one_link_home()
        wd = self.watchdog()
        self.prober.fail("u-main")
        self.prober.fail("u-fall")
        self.run_ticks(wd, 3)
        self.assertEqual(self.up_calls(), ["u-fall", "u-main"])
        self.assertEqual(self.active_uuid(), "u-main", "rests on main")
        down = self.events("all_down")
        self.assertEqual(len(down), 1)
        self.assertEqual([a["to"]["uuid"] for a in down[0]["attempts"]], ["u-fall", "u-main"])
        fall_try = down[0]["attempts"][0]
        self.assertFalse(fall_try["restored"])
        self.assertLessEqual(fall_try["test_seconds"], 60)
        self.assertGreaterEqual(fall_try["test_seconds"], 50)
        self.run_ticks(wd, 120)  # about an hour
        ups = self.up_calls()
        self.assertLessEqual(len(ups), 10, ups)
        self.assertEqual(len(self.events("all_down")), 1)
        self.assertEqual([e for e in self.events("switch") if not e["restored"]], [])
        # Internet back on main: one all_down_end line, no switch.
        self.prober.heal("u-main")
        n = len(self.up_calls())
        self.run_ticks(wd, 3)
        self.assertEqual(len(self.up_calls()), n)
        end = self.events("all_down_end")
        self.assertEqual(len(end), 1)
        self.assertEqual(end[0]["on"]["uuid"], "u-main")
        self.assertGreater(end[0]["cycles"], 1)

    def test_all_down_backoff_grows(self):
        self.one_link_home()
        wd = self.watchdog(all_down_backoff=60, all_down_backoff_max=480)
        self.prober.fail("u-main")
        self.prober.fail("u-fall")
        cycle_starts, seen = [], 0
        for _ in range(120):
            wd.tick()
            if len(self.up_calls()) > seen:
                if not cycle_starts or self.clock.t - cycle_starts[-1] > 100:
                    cycle_starts.append(self.clock.t)
                seen = len(self.up_calls())
            self.clock.sleep(wd.cfg.interval)
        gaps = [b - a for a, b in zip(cycle_starts, cycle_starts[1:])]
        self.assertGreaterEqual(len(gaps), 3, cycle_starts)
        self.assertTrue(all(b > a for a, b in zip(gaps, gaps[1:4])), gaps)
        self.assertLessEqual(max(gaps), wd.cfg.all_down_backoff_max + 200)

    def test_fallback_test_window_starts_after_up(self):
        # L8: a slow `connection up` does not eat the 60 s test window.
        self.one_link_home()
        nm = netwatch.NM(self.nmcli, 20, 45)
        real_up = nm.up

        def slow_up(uuid):
            real_up(uuid)
            self.clock.sleep(40)

        nm.up = slow_up
        wd = self.watchdog(nm=nm)
        self.prober.fail("u-main")
        self.prober.fail("u-fall")
        before = len(self.prober.calls)
        self.run_ticks(wd, 3)
        fall_checks = [c for c in self.prober.calls[before:] if c[1] == "u-fall"]
        self.assertGreaterEqual(len(fall_checks), 6, "the whole window is used after up")

    def test_return_to_main_after_30_minutes(self):
        self.one_link_home()
        wd = self.watchdog()
        self.prober.fail("u-main")
        self.run_ticks(wd, 3)
        self.assertEqual(self.active_uuid(), "u-fall")
        self.prober.heal("u-main")
        # Before 30 minutes after the switch: stay on the fallback.
        self.run_ticks(wd, 55)
        self.assertEqual(self.up_calls(), ["u-fall"])
        self.run_ticks(wd, 6)
        self.assertEqual(self.up_calls(), ["u-fall", "u-main"])
        self.assertEqual(self.active_uuid(), "u-main")
        ret = self.events("switch")[-1]
        self.assertEqual(ret["reason"], "return")
        self.assertTrue(ret["restored"])
        # Back on main: no more retries.
        self.run_ticks(wd, 70)
        self.assertEqual(self.up_calls(), ["u-fall", "u-main"])

    def test_failed_return_goes_back_and_retries_later(self):
        self.one_link_home()
        wd = self.watchdog()
        self.prober.fail("u-main")
        self.run_ticks(wd, 3)
        self.run_ticks(wd, 61)
        self.assertEqual(self.up_calls(), ["u-fall", "u-main", "u-fall"])
        self.assertEqual(self.active_uuid(), "u-fall")
        # M4: a failed return is a main_retry line, not a failed repair.
        retry = self.events("main_retry")
        self.assertEqual(len(retry), 1)
        self.assertFalse(retry[0]["attempt"]["restored"])
        self.assertEqual(retry[0]["next_retry_seconds"], 3600)
        back = self.events("switch")[-1]
        self.assertEqual((back["reason"], back["restored"]), ("back", True))
        self.assertEqual([e for e in self.events("switch") if not e["restored"]], [])

    def test_main_retry_backs_off_after_repeated_failures(self):
        # M4: an unavailable main is retried after 30 min, then 1 h, 2 h...
        # Scaled: retry every 2 min, capped at 8 min (defaults 30 min / 8 h).
        self.one_link_home()
        wd = self.watchdog(main_retry=120, main_retry_max=480)
        self.prober.fail("u-main")
        self.run_ticks(wd, 3)
        self.run_ticks(wd, 2 * (2 + 4 + 8) + 1)
        retries = self.events("main_retry")
        self.assertEqual([r["next_retry_seconds"] for r in retries], [240, 480, 480][: len(retries)])
        self.assertGreaterEqual(len(retries), 2)
        n = len(retries)
        self.run_ticks(wd, 2 * 8 * 3)
        self.assertLessEqual(len(self.events("main_retry")) - n, 4)
        self.assertEqual(max(r["next_retry_seconds"] for r in self.events("main_retry")), 480)

    def test_unavailable_fallback_tries_the_next_one(self):
        third = {"name": "Neighbour", "uuid": "u-third", "type": netwatch.WIFI, "priority": -5}
        main = dict(MAIN, device=WLAN, state="activated", active_path="/ac/1")
        self.write_state([main, FALL, third], up_fails=["u-fall"])
        wd = self.watchdog()
        self.prober.fail("u-main")
        self.run_ticks(wd, 3)
        self.assertEqual(self.up_calls(), ["u-fall", "u-third"])
        (sw,) = self.events("switch")
        self.assertTrue(sw["ok"] and sw["restored"])
        self.assertEqual(sw["to"]["uuid"], "u-third")
        (failed,) = sw["attempts"]
        self.assertFalse(failed["ok"])
        self.assertIn("activation failed", failed["error"])
        self.assertEqual(self.active_uuid(), "u-third")

    def test_nothing_comes_up_brings_the_previous_back(self):
        self.one_link_home(up_fails=["u-fall"])
        wd = self.watchdog()
        self.prober.fail("u-main")
        self.run_ticks(wd, 3)
        self.assertEqual(self.up_calls(), ["u-fall", "u-main"])
        self.assertEqual(self.active_uuid(), "u-main")
        self.assertEqual(self.events("switch"), [])
        (down,) = self.events("all_down")
        self.assertEqual(down["rest_on"]["uuid"], "u-main")

    def test_main_reconnect_restores(self):
        # L2: the main is associated but has no traffic and the fallback is
        # unavailable: a reconnect of main itself is tried and logged.
        self.one_link_home(up_fails=["u-fall"])
        wd = self.watchdog()
        self.prober.fail("u-main")
        self.run_ticks(wd, 2)
        real_up = wd.nm.up

        def up_heals(uuid):
            real_up(uuid)
            if uuid == "u-main":
                self.prober.heal("u-main")

        wd.nm.up = up_heals
        self.run_ticks(wd, 1)
        (sw,) = self.events("switch")
        self.assertEqual((sw["reason"], sw["restored"]), ("reconnect", True))

    def test_only_one_candidate_still_reconnects(self):
        # L2: with a single saved connection a dead link was never acted on.
        main = dict(MAIN, device=WLAN, state="activated", active_path="/ac/1")
        self.write_state([main])
        wd = self.watchdog()
        self.prober.fail("u-main")
        self.run_ticks(wd, 3)
        self.assertEqual(self.up_calls(), ["u-main"])
        self.assertEqual(len(self.events("all_down")), 1)

    def test_failover_after_a_lost_connection_starts_after_it(self):
        # L1: main loses its connection (NM is cycling it): the first target
        # is the fallback, not the main again.
        self.one_link_home()
        wd = self.watchdog()
        self.run_ticks(wd, 1)
        st = self.state()
        st["conns"][0].update(device="", state="", active_path="")
        with open(self.state_path, "w") as f:
            json.dump(st, f)
        self.run_ticks(wd, 3)
        self.assertEqual(self.up_calls(), ["u-fall"])

    def test_hand_connected_network_is_never_switched_away(self):
        # H2: a saved Wi-Fi with autoconnect off, brought up by hand, works.
        guest = {"name": "Guest", "uuid": "u-guest", "type": netwatch.WIFI, "priority": 0,
                 "autoconnect": False, "device": WLAN, "state": "activated", "active_path": "/ac/9"}
        self.write_state([MAIN, FALL, guest])
        wd = self.watchdog()
        self.run_ticks(wd, 200)
        self.assertEqual(self.up_calls(), [])
        self.assertEqual(self.active_uuid(), "u-guest")
        self.assertEqual(self.events("switch"), [])

    def test_excluded_network_that_works_is_never_switched_away(self):
        ex = {"name": "Excluded", "uuid": "u-ex", "type": netwatch.WIFI, "priority": 3,
              "device": WLAN, "state": "activated", "active_path": "/ac/9"}
        self.write_state([MAIN, FALL, ex])
        wd = self.watchdog(exclude=["Excluded"])
        self.run_ticks(wd, 200)
        self.assertEqual(self.up_calls(), [])
        self.assertEqual(self.active_uuid(), "u-ex")

    def test_hand_connected_network_that_fails_is_replaced(self):
        guest = {"name": "Guest", "uuid": "u-guest", "type": netwatch.WIFI, "priority": 0,
                 "autoconnect": False, "device": WLAN, "state": "activated", "active_path": "/ac/9"}
        self.write_state([MAIN, FALL, guest])
        wd = self.watchdog()
        self.prober.fail("u-guest")
        self.run_ticks(wd, 3)
        self.assertEqual(self.up_calls(), ["u-main"])

    def test_no_active_connection_counts_as_failure(self):
        self.write_state([MAIN, FALL])
        wd = self.watchdog()
        self.run_ticks(wd, 2)
        self.assertEqual(self.up_calls(), [])
        self.run_ticks(wd, 1)
        self.assertEqual(self.up_calls(), ["u-main"])

    def test_excluded_and_no_autoconnect_are_never_targets(self):
        off = {"name": "Off", "uuid": "u-off", "type": netwatch.WIFI, "priority": 5, "autoconnect": False}
        ex = {"name": "Excluded", "uuid": "u-ex", "type": netwatch.WIFI, "priority": 3}
        vpn = {"name": "VPN", "uuid": "u-vpn", "type": "vpn", "priority": 4}
        main = dict(MAIN, device=WLAN, state="activated", active_path="/ac/1")
        self.write_state([main, off, ex, vpn, FALL])
        wd = self.watchdog(exclude=["Excluded"])
        self.prober.fail("u-main")
        self.run_ticks(wd, 3)
        self.assertEqual(self.up_calls(), ["u-fall"])

    def test_nmcli_error_is_logged_once_and_never_switches(self):
        self.one_link_home()
        wd = self.watchdog(nmcli=os.path.join(self.dir, "missing-nmcli"))
        self.run_ticks(wd, 10)
        self.assertEqual(len(self.events("nm_error")), 1)
        self.assertEqual(self.events("switch"), [])


class TwoLinks(Base):
    def two_links(self):
        wired = dict(WIRED, device=ETH, state="activated", active_path="/ac/1")
        main = dict(MAIN, device=WLAN, state="activated", active_path="/ac/2")
        self.write_state([wired, main, FALL], devices={WLAN: netwatch.WIFI, ETH: netwatch.ETHERNET})

    def test_both_links_up_moves_only_the_route(self):
        self.two_links()
        wd = self.watchdog()
        self.run_ticks(wd, 1)
        self.assertEqual(self.state()["metrics"], {ETH: 50, WLAN: 1000})
        self.assertEqual(len(self.events("route")), 1)
        self.prober.fail("u-wired")
        self.run_ticks(wd, 3)
        self.assertEqual(self.up_calls(), [], "no connection is brought up or down")
        self.assertEqual(self.active_uuid(ETH), "u-wired")
        self.assertEqual(self.active_uuid(WLAN), "u-main")
        self.assertEqual(self.state()["metrics"], {ETH: 1000, WLAN: 50})
        sw = self.events("switch")
        self.assertEqual(len(sw), 1)
        self.assertEqual((sw[0]["mode"], sw[0]["reason"], sw[0]["restored"]), ("route", "failover", True))
        # The new preferred link is checked from now on; it passes, no more moves.
        self.run_ticks(wd, 10)
        self.assertEqual(len(self.events("switch")), 1)
        self.assertEqual(len(self.events("route")), 1)
        # The main link recovers: the route moves back after 30 minutes, no up.
        self.prober.heal("u-wired")
        self.run_ticks(wd, 60)
        self.assertEqual(self.state()["metrics"], {ETH: 50, WLAN: 1000})
        self.assertEqual(self.events("switch")[-1]["reason"], "return")
        self.assertEqual(self.up_calls(), [])

    def test_main_link_still_down_at_retry_is_not_used(self):
        self.two_links()
        wd = self.watchdog()
        self.run_ticks(wd, 1)
        self.prober.fail("u-wired")
        self.run_ticks(wd, 3 + 61)
        self.assertEqual(self.state()["metrics"], {ETH: 1000, WLAN: 50})
        self.assertEqual(len(self.events("switch")), 1)
        self.assertGreaterEqual(len(self.events("main_retry")), 1)
        self.assertEqual(self.up_calls(), [])

    def test_wifi_switch_keeps_the_cable_link(self):
        # Wi-Fi carries the traffic (Ethernet failed earlier); then the
        # Wi-Fi fails too: the next Wi-Fi comes up on the card, the cable link
        # stays up, and the route follows the new Wi-Fi.
        self.two_links()
        wd = self.watchdog()
        self.prober.fail("u-wired")
        self.run_ticks(wd, 3)
        self.prober.fail("u-main")
        self.run_ticks(wd, 3)
        self.assertEqual(self.up_calls(), ["u-fall"])
        self.assertEqual(self.active_uuid(ETH), "u-wired")
        self.assertEqual(self.active_uuid(WLAN), "u-fall")
        self.assertEqual(self.state()["metrics"][WLAN], 50)
        self.assertEqual(self.state()["metrics"][ETH], 1000)

    def test_working_excluded_link_is_not_dropped_for_a_candidate(self):
        # H2 with two devices: the cable fails, the Wi-Fi card carries an
        # excluded network that works. No Wi-Fi candidate is brought up over it.
        wired = dict(WIRED, device=ETH, state="activated", active_path="/ac/1")
        ex = {"name": "Excluded", "uuid": "u-ex", "type": netwatch.WIFI, "priority": 3,
              "device": WLAN, "state": "activated", "active_path": "/ac/2"}
        self.write_state([wired, MAIN, FALL, ex], devices={WLAN: netwatch.WIFI, ETH: netwatch.ETHERNET})
        wd = self.watchdog(exclude=["Excluded"])
        self.run_ticks(wd, 1)
        self.prober.fail("u-wired")
        self.run_ticks(wd, 10)
        self.assertNotIn("u-main", self.up_calls())
        self.assertNotIn("u-fall", self.up_calls())
        self.assertEqual(self.active_uuid(WLAN), "u-ex")

    def test_route_moves_only_to_a_link_that_passes(self):
        # M1: the wired link fails while the Wi-Fi is associated with no
        # traffic. The route does not move to the dead Wi-Fi; when the
        # cable heals, the route is on the cable again without waiting for
        # the 30-minute retry.
        self.two_links()
        wd = self.watchdog()
        self.run_ticks(wd, 1)
        self.assertEqual(self.state()["metrics"], {ETH: 50, WLAN: 1000})
        self.prober.fail("u-wired")
        self.prober.fail("u-main")
        self.prober.fail("u-fall")
        self.run_ticks(wd, 3)
        self.assertNotEqual(self.state()["metrics"].get(WLAN), 50, "route moved to a dead link")
        self.assertEqual(self.active_uuid(ETH), "u-wired")
        self.prober.heal("u-wired")
        self.run_ticks(wd, 20)  # 10 minutes
        self.assertEqual(self.state()["metrics"][ETH], 50)
        self.assertLess(self.state()["metrics"][ETH], self.state()["metrics"][WLAN])

    def test_restart_keeps_the_last_good_route(self):
        # M2: the route was moved to Wi-Fi because the cable failed; a new
        # instance (restart) keeps it there.
        self.two_links()
        sp = os.path.join(self.dir, "state.json")
        wd = self.watchdog(state=sp)
        self.run_ticks(wd, 1)
        self.prober.fail("u-wired")
        self.run_ticks(wd, 3)
        self.assertEqual(self.state()["metrics"], {ETH: 1000, WLAN: 50})
        wd2 = self.watchdog(state=sp)
        self.run_ticks(wd2, 1)
        self.assertEqual(self.state()["metrics"], {ETH: 1000, WLAN: 50})
        # Even with the state file lost, a restart checks before moving.
        os.unlink(sp)
        wd3 = self.watchdog(state=sp)
        self.run_ticks(wd3, 1)
        self.assertEqual(self.state()["metrics"], {ETH: 1000, WLAN: 50})

    def test_restart_without_state_does_not_move_route_to_dead_link(self):
        self.two_links()
        st = self.state()
        st["metrics"] = {ETH: 1000, WLAN: 50}
        with open(self.state_path, "w") as f:
            json.dump(st, f)
        self.prober.fail("u-wired")
        wd = self.watchdog()
        self.run_ticks(wd, 1)
        self.assertEqual(self.state()["metrics"], {ETH: 1000, WLAN: 50})

    def test_partial_route_change_never_leaves_two_preferred(self):
        # L6: the metric of the preferred device is set last.
        wired = dict(WIRED, device=ETH, state="activated", active_path="/ac/1")
        main = dict(MAIN, device=WLAN, state="activated", active_path="/ac/2")
        self.write_state([wired, main, FALL], devices={WLAN: netwatch.WIFI, ETH: netwatch.ETHERNET})
        st = self.state()
        st["metrics"] = {ETH: 1000, WLAN: 50}
        st["modify_fails"] = [WLAN]
        with open(self.state_path, "w") as f:
            json.dump(st, f)
        wd = self.watchdog()
        self.run_ticks(wd, 1)
        m = self.state()["metrics"]
        self.assertFalse(m.get(ETH) == m.get(WLAN) == 50, m)
        # The failure is logged once, not every tick (M5).
        self.run_ticks(wd, 10)
        self.assertEqual(len([e for e in self.events("route") if e.get("ok") is False]), 1)

    def test_cable_plugged_in_later_takes_the_route_by_priority(self):
        main = dict(MAIN, device=WLAN, state="activated", active_path="/ac/2")
        self.write_state([WIRED, main, FALL], devices={WLAN: netwatch.WIFI, ETH: netwatch.ETHERNET})
        wd = self.watchdog()
        self.run_ticks(wd, 2)
        self.assertEqual(self.state()["metrics"], {})
        # The cable goes in and NetworkManager activates the wired profile.
        st = self.state()
        st["conns"][0].update(device=ETH, state="activated", active_path="/ac/3")
        with open(self.state_path, "w") as f:
            json.dump(st, f)
        self.run_ticks(wd, 1)
        # The current (Wi-Fi) link keeps the route until a switch or a retry.
        self.assertEqual(self.state()["metrics"], {ETH: 1000, WLAN: 50})
        self.run_ticks(wd, 60)
        self.assertEqual(self.state()["metrics"], {ETH: 50, WLAN: 1000})
        self.assertEqual(self.events("switch")[-1]["reason"], "return")


class Config(unittest.TestCase):
    def test_defaults_are_the_documented_values(self):
        cfg = netwatch.config_from_dict({})
        self.assertEqual((cfg.interval, cfg.failures_before_switch, cfg.main_retry, cfg.fallback_test_window), (30, 3, 1800, 60))
        self.assertGreaterEqual(len(cfg.hosts), 3)

    def test_example_file_matches_defaults(self):
        cfg = netwatch.load_config(os.path.join(os.path.dirname(HERE), "netwatch.toml.example"))
        self.assertEqual(cfg, netwatch.config_from_dict({}))

    def test_bad_values_refused(self):
        for raw in (
            {"intervall": 30},
            {"hosts": ["one.example"]},
            {"hosts": ["a", "b"], "hosts_required": 3},
            {"interval": "30"},
            {"interval": True},
            {"preferred_metric": 1000, "other_metric": 1000},
            {"nmcli": "nmcli"},
            {"hosts": ["a", "a"]},
            {"log_path": "/tmp/events.jsonl"},
            {"probe_attempts": 0},
            {"probe_attempts": 6},
            {"all_down_backoff": 600, "all_down_backoff_max": 300},
            {"main_retry_max": 60},
        ):
            with self.subTest(raw=raw), self.assertRaises(netwatch.ConfigError):
                netwatch.config_from_dict(raw)

    def test_check_config_cli(self):
        with tempfile.NamedTemporaryFile("w", suffix=".toml", delete=False) as f:
            f.write("interval = 2\n")
        try:
            self.assertEqual(netwatch.main(["--config", f.name, "--check-config"]), 2)
        finally:
            os.unlink(f.name)


class Parsing(unittest.TestCase):
    def test_split_terse_escapes(self):
        self.assertEqual(netwatch.split_terse(r"Home\: 5G:u1:x\\y:"), ["Home: 5G", "u1", "x\\y", ""])

    def test_dns_query_and_answer(self):
        q = netwatch.build_query("www.example.org", 0x1234)
        self.assertEqual(q[:2], b"\x12\x34")
        self.assertIn(b"\x03www\x07example\x03org\x00", q)
        # Answer: the question, a CNAME, then an A record via a name pointer.
        header = struct.pack(">HHHHHH", 0x1234, 0x8180, 1, 2, 0, 0)
        question = q[12:]
        cname = b"\xc0\x0c" + struct.pack(">HHIH", 5, 1, 60, 4) + b"\x01x\xc0\x10"
        a = b"\xc0\x0c" + struct.pack(">HHIH", 1, 1, 60, 4) + socket.inet_aton("198.51.100.7")
        self.assertEqual(netwatch.parse_response(header + question + cname + a, 0x1234), ["198.51.100.7"])
        with self.assertRaises(ValueError):
            netwatch.parse_response(header + question + a, 0x9999)
        nx = struct.pack(">HHHHHH", 0x1234, 0x8183, 1, 0, 0, 0) + question
        with self.assertRaises(ValueError):
            netwatch.parse_response(nx, 0x1234)


class NmcliOutput(Base):
    def test_ipv6_dns_servers_are_unescaped(self):
        self.one_link_home()
        st = self.state()
        st["dns"][WLAN] = ["192.0.2.53", "fd00::53"]
        with open(self.state_path, "w") as f:
            json.dump(st, f)
        nm = netwatch.NM(self.nmcli, 20, 45)
        self.assertEqual(nm.dns_servers(WLAN), ["192.0.2.53", "fd00::53"])

    def test_name_that_is_not_utf8_does_not_stop_the_checks(self):
        # L3: an odd connection name made every tick raise.
        odd = {"name": "Cafe", "name_bytes_hex": "436166e9", "uuid": "u-odd", "type": netwatch.WIFI, "priority": 1}
        self.write_state([dict(MAIN, device=WLAN, state="activated", active_path="/ac/1"), odd, FALL])
        nm = netwatch.NM(self.nmcli, 20, 45)
        conns = nm.connections()
        self.assertEqual(len(conns), 3)
        wd = self.watchdog()
        self.prober.fail("u-main")
        self.run_ticks(wd, 3)
        self.assertEqual(self.up_calls(), ["u-odd"])


class ProberRule(unittest.TestCase):
    """The real Prober's pass rule, with its per-host probe replaced."""

    def prober(self, failing):
        class P(netwatch.Prober):
            def probe(self, host, device, servers):
                if host in failing:
                    raise OSError("down")

        return P(1)

    def test_one_host_down_passes(self):
        r = self.prober({"b.example"}).check(WLAN, ["192.0.2.53"], tuple(HOSTS), 2)
        self.assertTrue(r.ok)
        self.assertEqual((r.passed, r.total), (2, 3))

    def test_two_hosts_down_fails(self):
        r = self.prober({"a.example", "c.example"}).check(WLAN, ["192.0.2.53"], tuple(HOSTS), 2)
        self.assertFalse(r.ok)
        self.assertEqual(set(r.errors), {"a.example", "c.example"})

    def test_a_slow_first_try_is_retried(self):
        # M3: a busy uplink loses a DNS packet or times out a handshake once.
        tries = {}

        class P(netwatch.Prober):
            def probe(self, host, device, servers):
                tries[host] = tries.get(host, 0) + 1
                if tries[host] == 1:
                    raise OSError("timed out")

        r = P(1).check(WLAN, ["192.0.2.53"], tuple(HOSTS), 2)
        self.assertTrue(r.ok)
        self.assertEqual(tries, {h: 2 for h in HOSTS})

    def test_a_dead_host_is_tried_attempts_times(self):
        tries = []

        class P(netwatch.Prober):
            def probe(self, host, device, servers):
                tries.append(host)
                raise OSError("down")

        r = P(1, 3).check(WLAN, ["192.0.2.53"], ("a.example", "b.example"), 1)
        self.assertFalse(r.ok)
        self.assertEqual(len(tries), 6)


class Log(Base):
    def test_log_lines_and_mode(self):
        log = netwatch.EventLog(self.log_path)
        old = os.umask(0)
        try:
            log.write("start", pid=1)
            log.write("stop")
        finally:
            os.umask(old)
        self.assertEqual(stat.S_IMODE(os.stat(self.log_path).st_mode), 0o640)
        with open(self.log_path) as f:
            lines = f.read().splitlines()
        self.assertEqual([json.loads(l)["event"] for l in lines], ["start", "stop"])

    def test_run_loop_writes_start_and_stop(self):
        self.one_link_home()
        wd = self.watchdog()

        class StopAfter:
            def __init__(self, n):
                self.n = n

            def is_set(self):
                return self.n <= 0

            def wait(self, _):
                self.n -= 1

        wd.run(StopAfter(2))
        kinds = [e["event"] for e in self.events()]
        self.assertEqual(kinds, ["start", "stop"])

    class StopAfter:
        def __init__(self, n):
            self.n = n

        def is_set(self):
            return self.n <= 0

        def wait(self, _):
            self.n -= 1

    def test_unwritable_log_never_stops_the_watchdog(self):
        # H1: the log directory is missing (or the disk full): run() keeps
        # checking and switching; the lines go to stderr.
        self.one_link_home()
        self.log_path = os.path.join(self.dir, "missing", "events.jsonl")
        wd = self.watchdog()
        wd.sleep = lambda s: self.clock.sleep(s)
        self.prober.fail("u-main")
        stop = self.StopAfter(4)
        orig_wait = stop.wait

        def wait(t):
            self.clock.sleep(wd.cfg.interval)
            orig_wait(t)

        stop.wait = wait
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            wd.run(stop)
        self.assertEqual(self.up_calls(), ["u-fall"], "the watchdog still switched")
        self.assertIn('"event": "switch"', err.getvalue())
        self.assertEqual(err.getvalue().count("cannot write"), 1)

    def test_write_error_mid_tick_does_not_escape_run(self):
        self.one_link_home()
        wd = self.watchdog()

        def boom():
            raise RuntimeError("tick failed")

        wd.tick = boom
        # The log file cannot be written (a directory in its place): the
        # `error` line written by the exception handler must not escape run().
        os.mkdir(self.log_path)
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            wd.run(self.StopAfter(3))
        self.assertIn("tick failed", err.getvalue())

    def test_repeated_errors_are_logged_once(self):
        # M5: an exception every tick was a line every tick.
        self.one_link_home()
        wd = self.watchdog()

        def boom():
            raise RuntimeError("same failure")

        wd.tick = boom
        wd.run(self.StopAfter(10))
        self.assertEqual(len(self.events("error")), 1)

    def test_log_size_cap_keeps_repairs(self):
        log = netwatch.EventLog(self.log_path, max_bytes=65536)
        with contextlib.redirect_stderr(io.StringIO()):
            for _ in range(2000):
                log.write("route", reason="links", pad="x" * 100)
            log.write("switch", reason="failover")
        size = os.path.getsize(self.log_path)
        self.assertLess(size, 65536 + 1024)
        kinds = [e["event"] for e in self.events()]
        self.assertEqual(kinds.count("log_full"), 1)
        self.assertEqual(kinds[-1], "switch")

    def test_state_write_error_is_logged_once_and_ignored(self):
        self.two_links_for_state()
        sp = os.path.join(self.dir, "no-such-dir", "state.json")
        wd = self.watchdog(state=sp)
        self.prober.fail("u-main")
        self.run_ticks(wd, 4)
        self.assertEqual(self.up_calls(), ["u-fall"])
        self.assertEqual(len(self.events("state_error")), 1)

    def two_links_for_state(self):
        self.one_link_home()


if __name__ == "__main__":
    unittest.main()
