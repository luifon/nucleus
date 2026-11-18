#!/usr/bin/env python3
"""Homelab network watchdog: a standalone systemd system service.

A system service that needs nothing else from this repository: it imports
no other module, reads no other file than its config, state and log, and
needs no other process than NetworkManager. Python 3.11+ standard library
only.

Every `interval` seconds it checks the real internet through the current
connection: for each probe host a DNS query to the connection's own DNS
servers and an HTTPS request with certificate verification, both bound to the
connection's device, retried once. A check passes when at least
`hosts_required` hosts pass. After `failures_before_switch` failed checks in a
row it runs one repair cycle: the route moves to another active link that
passes, else the next saved NetworkManager connections by autoconnect
priority are brought up and tested for up to `fallback_test_window` seconds.
A link that passes is never switched away. When nothing restores the
internet it rests on the main connection and backs off. On a fallback it
retries the main connection (the first by priority) every `main_retry`
seconds, doubling after each failed retry.

When two links are active on different devices (Ethernet and Wi-Fi), both
stay up and a switch only moves the default route, to a link that has just
passed a check: the preferred device gets the lower route metric through
`nmcli device modify` (temporary, never written to the profile).

Writing the log or the state file never stops the watchdog.

Every switch is one JSON line in the events log (format in
tools/netwatch/README.md, "The events log"). Run as root by the
systemd system unit nucleus-netwatch.service.

Usage:
  netwatch.py --config /etc/nucleus-netwatch/netwatch.toml            # the service
  netwatch.py --config <file> --check-config                          # validate only
  netwatch.py --config <file> --status                                # read-only: candidates and links
"""

from __future__ import annotations

import argparse
import json
import os
import random
import signal
import socket
import ssl
import struct
import subprocess
import sys
import threading
import time
import tomllib
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from datetime import datetime, timezone

LOG_FORMAT_VERSION = 1

WIFI = "802-11-wireless"
ETHERNET = "802-3-ethernet"
CANDIDATE_TYPES = (WIFI, ETHERNET)
# Connections that carry traffic on a physical device. Only these are checked
# and only their devices get route metrics (a Docker bridge or a Tailscale tun
# is never touched).
LINK_TYPES = (WIFI, ETHERNET)

# Fixed paths: the unit allows writes only to these two directories
# (ReadWritePaths, StateDirectory), so they are not configurable.
LOG_PATH = "/var/log/nucleus-netwatch/events.jsonl"
STATE_PATH = "/var/lib/nucleus-netwatch/state.json"

# Lines still written when the log has reached log_max_bytes: the repairs.
LOG_ALWAYS = ("switch", "all_down", "all_down_end")

DEFAULTS = {
    "interval": 30,
    "failures_before_switch": 3,
    "fallback_test_window": 60,
    "fallback_test_every": 10,
    "main_retry": 1800,
    "hosts": ["www.google.com", "www.cloudflare.com", "www.wikipedia.org"],
    "hosts_required": 2,
    "probe_timeout": 5,
    "probe_attempts": 2,
    "all_down_backoff": 300,
    "all_down_backoff_max": 3600,
    "main_retry_max": 28800,
    "nmcli": "/usr/bin/nmcli",
    "nmcli_timeout": 20,
    "connect_wait": 45,
    "log_max_bytes": 8 * 1024 * 1024,
    "exclude": [],
    "preferred_metric": 50,
    "other_metric": 1000,
}


# --- config ------------------------------------------------------------------


class ConfigError(Exception):
    pass


@dataclass(frozen=True)
class Config:
    interval: int
    failures_before_switch: int
    fallback_test_window: int
    fallback_test_every: int
    main_retry: int
    hosts: tuple
    hosts_required: int
    probe_timeout: int
    probe_attempts: int
    all_down_backoff: int
    all_down_backoff_max: int
    main_retry_max: int
    nmcli: str
    nmcli_timeout: int
    connect_wait: int
    log_max_bytes: int
    exclude: tuple
    preferred_metric: int
    other_metric: int


def config_from_dict(raw: dict) -> Config:
    """Validate a parsed config. Unknown keys and bad values are refused."""
    unknown = sorted(set(raw) - set(DEFAULTS))
    if unknown:
        raise ConfigError(f"unknown keys: {', '.join(unknown)}")
    values = dict(DEFAULTS)
    values.update(raw)

    def int_at_least(key: str, low: int) -> None:
        v = values[key]
        if not isinstance(v, int) or isinstance(v, bool) or v < low:
            raise ConfigError(f"{key} must be an integer >= {low}")

    for key, low in (
        ("interval", 5),
        ("failures_before_switch", 1),
        ("fallback_test_window", 1),
        ("fallback_test_every", 1),
        ("main_retry", 60),
        ("hosts_required", 1),
        ("probe_timeout", 1),
        ("probe_attempts", 1),
        ("all_down_backoff", 30),
        ("all_down_backoff_max", 30),
        ("main_retry_max", 60),
        ("log_max_bytes", 65536),
        ("nmcli_timeout", 1),
        ("connect_wait", 1),
        ("preferred_metric", 1),
        ("other_metric", 1),
    ):
        int_at_least(key, low)
    for key in ("hosts", "exclude"):
        v = values[key]
        if not isinstance(v, list) or not all(isinstance(x, str) and x for x in v):
            raise ConfigError(f"{key} must be a list of non-empty strings")
    if len(values["hosts"]) < 2:
        raise ConfigError("hosts needs at least two independent hosts")
    if len(set(values["hosts"])) != len(values["hosts"]):
        raise ConfigError("hosts has duplicates")
    if values["hosts_required"] > len(values["hosts"]):
        raise ConfigError("hosts_required is larger than the number of hosts")
    if values["preferred_metric"] >= values["other_metric"]:
        raise ConfigError("preferred_metric must be lower than other_metric")
    if values["probe_attempts"] > 5:
        raise ConfigError("probe_attempts must be at most 5")
    if values["all_down_backoff_max"] < values["all_down_backoff"]:
        raise ConfigError("all_down_backoff_max must be at least all_down_backoff")
    if values["main_retry_max"] < values["main_retry"]:
        raise ConfigError("main_retry_max must be at least main_retry")
    if not isinstance(values["nmcli"], str) or not values["nmcli"].startswith("/"):
        raise ConfigError("nmcli must be an absolute path")
    values["hosts"] = tuple(values["hosts"])
    values["exclude"] = tuple(values["exclude"])
    return Config(**values)


def load_config(path: str) -> Config:
    try:
        with open(path, "rb") as f:
            raw = tomllib.load(f)
    except OSError as e:
        raise ConfigError(f"cannot read {path}: {e.strerror}") from e
    except tomllib.TOMLDecodeError as e:
        raise ConfigError(f"{path}: {e}") from e
    return config_from_dict(raw)


# --- NetworkManager ------------------------------------------------------------


class NMError(Exception):
    pass


@dataclass(frozen=True)
class Conn:
    name: str
    uuid: str
    type: str
    autoconnect: bool
    priority: int
    device: str
    state: str
    active_path: str

    @property
    def active(self) -> bool:
        return self.state == "activated" and bool(self.device)

    def brief(self) -> dict:
        return {"name": self.name, "uuid": self.uuid, "type": self.type, "device": self.device}


CONN_FIELDS = "NAME,UUID,TYPE,AUTOCONNECT,AUTOCONNECT-PRIORITY,DEVICE,STATE,ACTIVE-PATH"


def split_terse(line: str) -> list:
    """Split one line of `nmcli -t -e yes` output (`\\:` and `\\\\` escaped)."""
    fields, cur, i = [], [], 0
    while i < len(line):
        ch = line[i]
        if ch == "\\" and i + 1 < len(line):
            cur.append(line[i + 1])
            i += 2
            continue
        if ch == ":":
            fields.append("".join(cur))
            cur = []
        else:
            cur.append(ch)
        i += 1
    fields.append("".join(cur))
    return fields


class NM:
    """The nmcli calls the watchdog makes. Nothing else touches the network."""

    def __init__(self, nmcli: str, timeout: int, connect_wait: int):
        self.nmcli = nmcli
        self.timeout = timeout
        self.connect_wait = connect_wait

    def _run(self, args: list, timeout: int) -> str:
        try:
            p = subprocess.run(
                [self.nmcli, *args],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=timeout,
                env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"},
            )
        except subprocess.TimeoutExpired as e:
            raise NMError(f"nmcli {args[0:3]} timed out") from e
        except (OSError, ValueError) as e:
            raise NMError(f"nmcli: {getattr(e, 'strerror', None) or e}") from e
        if p.returncode != 0:
            msg = (p.stderr or p.stdout).strip().splitlines()
            raise NMError(f"nmcli exit {p.returncode}: {msg[-1] if msg else ''}"[:300])
        return p.stdout

    def connections(self) -> list:
        out = self._run(["-t", "-e", "yes", "-f", CONN_FIELDS, "connection", "show"], self.timeout)
        conns = []
        for line in out.splitlines():
            if not line:
                continue
            f = split_terse(line)
            if len(f) != 8:
                raise NMError(f"unexpected connection line ({len(f)} fields)")
            try:
                prio = int(f[4])
            except ValueError as e:
                raise NMError(f"bad priority {f[4]!r}") from e
            conns.append(Conn(f[0], f[1], f[2], f[3] == "yes", prio, f[5], f[6], f[7]))
        return conns

    def dns_servers(self, device: str) -> list:
        out = self._run(["-t", "-f", "IP4.DNS,IP6.DNS", "device", "show", device], self.timeout)
        servers = []
        for line in out.splitlines():
            key, _, value = line.partition(":")
            if key.startswith(("IP4.DNS", "IP6.DNS")) and value:
                servers.append(value.replace("\\:", ":"))
        return servers

    def up(self, uuid: str) -> None:
        self._run(
            ["--wait", str(self.connect_wait), "connection", "up", "uuid", uuid],
            self.connect_wait + 15,
        )

    def set_metric(self, device: str, metric: int) -> None:
        self._run(
            ["device", "modify", device, "ipv4.route-metric", str(metric), "ipv6.route-metric", str(metric)],
            self.timeout,
        )


def candidates(conns: list, exclude: tuple) -> list:
    """Saved Wi-Fi and Ethernet connections with autoconnect on, by priority
    (highest first), then name. The first is the main connection."""
    out = [
        c
        for c in conns
        if c.type in CANDIDATE_TYPES and c.autoconnect and c.name not in exclude and c.uuid not in exclude
    ]
    out.sort(key=lambda c: (-c.priority, c.name, c.uuid))
    return out


def excluded(conn: Conn, exclude: tuple) -> bool:
    return conn.name in exclude or conn.uuid in exclude


def traffic_links(conns: list, cands: list) -> list:
    """Every active Wi-Fi and Ethernet connection, one per device, whatever
    its candidate status (autoconnect off, excluded, brought up by hand):
    candidates first in priority order, then the others by name. A working
    link here is never switched away."""
    rank = {c.uuid: i for i, c in enumerate(cands)}
    act = [c for c in conns if c.type in LINK_TYPES and c.active]
    act.sort(key=lambda c: (rank.get(c.uuid, len(rank)), c.name, c.uuid))
    seen, links = set(), []
    for c in act:
        if c.device not in seen:
            seen.add(c.device)
            links.append(c)
    return links


# --- probes ------------------------------------------------------------------


@dataclass
class CheckResult:
    ok: bool
    passed: int = 0
    total: int = 0
    errors: dict = field(default_factory=dict)

    def brief(self) -> dict:
        return {"passed": self.passed, "of": self.total}


def bind_device(sock: socket.socket, device: str) -> None:
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, device.encode() + b"\0")


def encode_name(name: str) -> bytes:
    out = b""
    for label in name.rstrip(".").split("."):
        raw = label.encode("idna")
        if not 0 < len(raw) < 64:
            raise ValueError(f"bad DNS label in {name!r}")
        out += bytes([len(raw)]) + raw
    return out + b"\0"


def build_query(name: str, qid: int) -> bytes:
    return struct.pack(">HHHHHH", qid, 0x0100, 1, 0, 0, 0) + encode_name(name) + struct.pack(">HH", 1, 1)


def _skip_name(data: bytes, pos: int) -> int:
    while True:
        if pos >= len(data):
            raise ValueError("truncated name")
        n = data[pos]
        if n == 0:
            return pos + 1
        if n & 0xC0 == 0xC0:
            return pos + 2
        pos += 1 + n


def parse_response(data: bytes, qid: int) -> list:
    """IPv4 addresses of the A records in a DNS answer for query `qid`."""
    if len(data) < 12:
        raise ValueError("short DNS answer")
    rid, flags, qd, an, _, _ = struct.unpack(">HHHHHH", data[:12])
    if rid != qid or not flags & 0x8000:
        raise ValueError("not the answer to our query")
    if flags & 0x000F:
        raise ValueError(f"DNS rcode {flags & 0x000F}")
    pos = 12
    for _ in range(qd):
        pos = _skip_name(data, pos) + 4
    addrs = []
    for _ in range(an):
        pos = _skip_name(data, pos)
        if pos + 10 > len(data):
            raise ValueError("truncated record")
        rtype, rclass, _, rdlen = struct.unpack(">HHIH", data[pos : pos + 10])
        pos += 10
        if rtype == 1 and rclass == 1 and rdlen == 4:
            addrs.append(socket.inet_ntoa(data[pos : pos + 4]))
        pos += rdlen
    return addrs


class Prober:
    """The real probes: DNS through the device's own servers, then HTTPS with
    certificate verification to the resolved address, both bound to the
    device."""

    def __init__(self, timeout: int, attempts: int = 2):
        self.timeout = timeout
        self.attempts = attempts
        self.ctx = ssl.create_default_context()

    def resolve(self, host: str, device: str, servers: list) -> str:
        last = "no DNS server on the device"
        for server in servers:
            family = socket.AF_INET6 if ":" in server else socket.AF_INET
            qid = random.getrandbits(16)
            try:
                with socket.socket(family, socket.SOCK_DGRAM) as s:
                    bind_device(s, device)
                    s.settimeout(self.timeout)
                    s.connect((server, 53))
                    s.send(build_query(host, qid))
                    addrs = parse_response(s.recv(4096), qid)
                if addrs:
                    return addrs[0]
                last = "no A record"
            except (OSError, ValueError) as e:
                last = f"dns: {e}"
        raise OSError(last)

    def https(self, host: str, ip: str, device: str) -> None:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as raw:
            bind_device(raw, device)
            raw.settimeout(self.timeout)
            raw.connect((ip, 443))
            with self.ctx.wrap_socket(raw, server_hostname=host) as tls:
                tls.sendall(
                    f"HEAD / HTTP/1.1\r\nHost: {host}\r\nUser-Agent: nucleus-netwatch\r\n"
                    "Connection: close\r\n\r\n".encode()
                )
                head = tls.recv(64)
        if not head.startswith(b"HTTP/"):
            raise OSError("no HTTP answer")

    def probe(self, host: str, device: str, servers: list) -> None:
        self.https(host, self.resolve(host, device, servers), device)

    def probe_host(self, host: str, device: str, servers: list) -> None:
        """One host passes when any of `attempts` tries (DNS and HTTPS) passes:
        a lost UDP packet or a slow handshake on a busy uplink is retried
        before it counts."""
        for attempt in range(self.attempts):
            try:
                self.probe(host, device, servers)
                return
            except Exception:  # noqa: BLE001 - retried, the last error counts
                if attempt + 1 >= self.attempts:
                    raise

    def check(self, device: str, servers: list, hosts: tuple, required: int) -> CheckResult:
        errors = {}
        with ThreadPoolExecutor(max_workers=len(hosts)) as pool:
            futures = {h: pool.submit(self.probe_host, h, device, servers) for h in hosts}
            for h, fut in futures.items():
                try:
                    fut.result()
                except Exception as e:  # noqa: BLE001 - every probe error is a failed host
                    errors[h] = str(e)[:200]
        passed = len(hosts) - len(errors)
        return CheckResult(passed >= required, passed, len(hosts), errors)


# --- events log and state -------------------------------------------------------


def _stderr(text: str) -> None:
    try:
        sys.stderr.write(text if text.endswith("\n") else text + "\n")
        sys.stderr.flush()
    except Exception:  # noqa: BLE001 - nowhere left to report to
        pass


class EventLog:
    """Append-only JSON lines, one per event, fsynced. The file is created
    0640; the install script makes the directory setgid to the reader group.

    Writing never raises: a full disk, a missing directory or a read-only
    path must not stop the watchdog. A line that cannot be written goes to
    stderr (the journal under systemd). Past `max_bytes` only the repair lines
    (LOG_ALWAYS) are still written; the others go to stderr, and one
    `log_full` line marks the cut. The file is never rotated, so a reader
    that keeps a byte offset needs no rotation handling."""

    def __init__(self, path: str, wall=None, max_bytes: int = DEFAULTS["log_max_bytes"]):
        self.path = path
        self.wall = wall or (lambda: datetime.now(timezone.utc))
        self.max_bytes = max_bytes
        self.full = False
        self.failing = False

    def _size(self) -> int:
        try:
            return os.stat(self.path).st_size
        except OSError:
            return 0

    def _append(self, line: bytes) -> None:
        fd = os.open(self.path, os.O_WRONLY | os.O_APPEND | os.O_CREAT | os.O_CLOEXEC | os.O_NOFOLLOW, 0o640)
        try:
            os.write(fd, line)
            os.fsync(fd)
        finally:
            os.close(fd)

    def _line(self, event: str, fields: dict) -> tuple:
        rec = {
            "v": LOG_FORMAT_VERSION,
            "ts": self.wall().strftime("%Y-%m-%dT%H:%M:%SZ"),
            "event": event,
            **fields,
        }
        return rec, (json.dumps(rec, sort_keys=True, separators=(",", ":"), default=str) + "\n").encode()

    def write(self, event: str, **fields) -> dict:
        rec = {"event": event, **fields}
        try:
            rec, line = self._line(event, fields)
            if event not in LOG_ALWAYS and self._size() >= self.max_bytes:
                if not self.full:
                    self.full = True
                    _, mark = self._line("log_full", {"max_bytes": self.max_bytes})
                    self._append(mark)
                _stderr("netwatch: " + line.decode())
                return rec
            self.full = False
            self._append(line)
            self.failing = False
        except Exception as e:  # noqa: BLE001 - logging must never stop the watchdog
            if not self.failing:
                self.failing = True
                _stderr(f"netwatch: cannot write {self.path}: {e}")
            try:
                _stderr("netwatch: " + json.dumps(rec, sort_keys=True, default=str))
            except Exception:  # noqa: BLE001
                pass
        return rec


class StateFile:
    """The connection that last carried working traffic, kept across
    restarts so a restart does not move the route back to a link the
    watchdog had moved away from. Loading never fails (a bad file is an
    empty state); a save error is the caller's to report."""

    def __init__(self, path: str):
        self.path = path

    def load(self) -> dict:
        try:
            with open(self.path, encoding="utf-8") as f:
                raw = json.load(f)
            return raw if isinstance(raw, dict) else {}
        except (OSError, ValueError):
            return {}

    def save(self, data: dict) -> None:
        tmp = f"{self.path}.tmp"
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_CLOEXEC | os.O_NOFOLLOW, 0o640)
        try:
            os.write(fd, json.dumps(data, sort_keys=True).encode())
            os.fsync(fd)
        finally:
            os.close(fd)
        os.replace(tmp, self.path)


# --- the watchdog -------------------------------------------------------------


class Watchdog:
    def __init__(self, cfg: Config, nm, prober, log: EventLog, clock=time.monotonic, sleep=time.sleep, state=None):
        self.cfg = cfg
        self.nm = nm
        self.prober = prober
        self.log = log
        self.clock = clock
        self.sleep = sleep
        self.state = state
        saved = state.load() if state else {}
        # The connection that carries (or last carried) the traffic. Kept when
        # nothing is active, so a failover starts after it.
        self.current_uuid = saved.get("current") if isinstance(saved.get("current"), str) else None
        self.failures = 0
        self.last_move = clock()  # a main retry waits main_retry from start too
        self.retry_interval = cfg.main_retry
        self.retry_failures = 0
        self.route_key = None
        self.down = None  # the all-down episode: since, cycles, backoff, next_at
        self.notes = {}  # dedupe: key -> the last line written for it

    # -- logging helpers

    def note(self, key: str, event: str, **fields) -> None:
        """Write `event` unless it is the same line as the last one for
        `key` (a condition that repeats every tick is logged once)."""
        sig = json.dumps([event, fields], sort_keys=True, default=str)
        if self.notes.get(key) == sig:
            return
        self.notes[key] = sig
        self.log.write(event, **fields)

    def clear(self, key: str) -> None:
        self.notes.pop(key, None)

    def set_current(self, uuid) -> None:
        if uuid == self.current_uuid:
            return
        self.current_uuid = uuid
        if self.state is None:
            return
        try:
            self.state.save({"v": 1, "current": uuid})
            self.clear("state")
        except Exception as e:  # noqa: BLE001 - a state error never stops the watchdog
            self.note("state", "state_error", error=f"{type(e).__name__}: {e}"[:300])

    # -- nmcli helpers

    def _read(self):
        conns = self.nm.connections()
        cands = candidates(conns, self.cfg.exclude)
        return conns, cands, traffic_links(conns, cands)

    def check(self, conn: Conn) -> CheckResult:
        try:
            servers = self.nm.dns_servers(conn.device)
        except NMError as e:
            return CheckResult(False, 0, len(self.cfg.hosts), {"nmcli": str(e)})
        return self.prober.check(conn.device, servers, self.cfg.hosts, self.cfg.hosts_required)

    def set_route(self, preferred: Conn, links: list) -> bool:
        """Lowest metric on the preferred device, the others above it. The
        others are raised first, so a failure part-way never leaves two
        devices at the preferred metric. Returns False (logged once) on an
        nmcli error; the next tick tries again."""
        if len(links) < 2:
            return True
        try:
            i = 0
            for link in links:
                if link.device != preferred.device:
                    self.nm.set_metric(link.device, self.cfg.other_metric + i)
                    i += 1
            self.nm.set_metric(preferred.device, self.cfg.preferred_metric)
        except NMError as e:
            self.route_key = None
            self.note("route", "route", reason="links", to=preferred.brief(), ok=False, error=str(e))
            return False
        self.route_key = self._route_key(preferred, links)
        self.clear("route")
        return True

    def _route_key(self, preferred: Conn, links: list):
        return (tuple((l.uuid, l.device, l.active_path) for l in links), preferred.uuid)

    def test(self, conn: Conn):
        """Check `conn` until it passes or `fallback_test_window` seconds
        after the connection came up (the window starts when `up` returned,
        not before it)."""
        started = self.clock()
        while True:
            last = self.check(conn)
            if last.ok:
                return True, last, started
            if self.clock() - started + self.cfg.fallback_test_every > self.cfg.fallback_test_window:
                return False, last, started
            self.sleep(self.cfg.fallback_test_every)

    # -- one tick

    def pick_current(self, links: list) -> tuple:
        """The link that carries the traffic, and the checks made to find
        it. A known current that is still active is kept. Otherwise (first
        start without state, or the current went away) the first link in
        order that passes a check; the metrics are only changed for a link
        that passed."""
        checked = {}
        if not links:
            return None, checked
        cur = next((l for l in links if l.uuid == self.current_uuid), None)
        if cur is None:
            if len(links) == 1:
                cur = links[0]
            else:
                for l in links:
                    checked[l.uuid] = self.check(l)
                    if checked[l.uuid].ok:
                        cur = l
                        break
                else:
                    cur = links[0]
            self.set_current(cur.uuid)
        return cur, checked

    def tick(self) -> None:
        try:
            _, cands, links = self._read()
        except NMError as e:
            self.note("trouble", "nm_error", error=str(e))
            return
        if not cands:
            self.note("trouble", "no_candidates")
            return
        self.clear("trouble")

        current, checked = self.pick_current(links)
        result = None
        if current is not None:
            result = checked.get(current.uuid) or self.check(current)
            if len(links) >= 2 and self._route_key(current, links) != self.route_key and result.ok:
                if self.set_route(current, links):
                    self.log.write("route", reason="links", to=current.brief(), links=[l.brief() for l in links])
        else:
            result = CheckResult(False, 0, len(self.cfg.hosts), {"": "no active connection"})

        if result.ok:
            self.failures = 0
            self.end_down(current)
            if current.uuid == cands[0].uuid:
                self.retry_failures, self.retry_interval = 0, self.cfg.main_retry
            elif self.should_retry_main(cands, current):
                self.retry_main(cands, links, current)
            return

        self.failures += 1
        if self.failures < self.cfg.failures_before_switch:
            return
        if self.down is not None and self.clock() < self.down["next_at"]:
            # Backing off: only route moves to an active link that passes.
            self.failover(cands, links, current, result, route_only=True)
            return
        self.failover(cands, links, current, result)

    # -- moves

    def _log_switch(self, reason, frm, to, mode, restored, last, test_seconds, attempts, **extra) -> None:
        self.log.write(
            "switch",
            reason=reason,
            ok=True,
            restored=restored,
            mode=mode,
            test_seconds=test_seconds,
            test_check=last.brief() if last else None,
            attempts=attempts,
            **{"from": frm.brief() if frm else None, "to": to.brief()},
            **extra,
        )

    def bring_up(self, target: Conn) -> tuple:
        """`nmcli connection up` the target, test it on its device, and move
        the route to it only after it passed. Returns (restored, info,
        conn): `info` describes the attempt for the log."""
        info = {"to": target.brief(), "mode": "connection"}
        try:
            self.nm.up(target.uuid)
            _, _, links = self._read()
            now = next((l for l in links if l.uuid == target.uuid), None)
            if now is None:
                raise NMError("connection is not active after up")
        except NMError as e:
            info.update(ok=False, error=str(e))
            return False, info, None
        restored, last, started = self.test(now)
        info.update(ok=True, restored=restored, test_seconds=round(self.clock() - started), test_check=last.brief(), to=now.brief())
        if restored and len(links) >= 2 and not self.set_route(now, links):
            info.update(restored=False, error="route not moved")
            return False, info, now
        return restored, info, now

    def _occupant_works(self, target: Conn, links: list, checked: dict) -> bool:
        """A passing connection is on the device `target` would take (same
        connection type): bringing the target up would drop it."""
        return any(l.type == target.type and l.uuid != target.uuid and checked.get(l.uuid, CheckResult(False)).ok for l in links)

    def failover(self, cands: list, links: list, current, result: CheckResult, route_only: bool = False) -> None:
        """One repair cycle: first move the route to another active link that
        passes a check (no link goes down), then bring up the inactive
        candidates after the current one (the current one last: a
        reconnect), each tested before it gets the route. A working link is
        never taken down. If nothing restores the internet, rest on the main
        connection and back off (one `all_down` line per episode)."""
        failures = self.failures
        extra = {"failures": failures, "failed_check": result.brief()}
        attempts = []
        checked = {current.uuid: result} if current else {}

        for l in links:
            if current is not None and l.uuid == current.uuid:
                continue
            checked[l.uuid] = r = self.check(l)
            if excluded(l, self.cfg.exclude):
                continue  # never a target, but a working one is never dropped
            if not r.ok:
                attempts.append({"to": l.brief(), "mode": "route", "ok": True, "restored": False, "test_check": r.brief()})
                continue
            if self.set_route(l, links):
                self.failures = 0
                self.last_move = self.clock()
                self.set_current(l.uuid)
                self._log_switch("failover", current, l, "route", True, r, 0, attempts, **extra)
                self.end_down(l)
                return
            attempts.append({"to": l.brief(), "mode": "route", "ok": False, "error": "route not moved"})
        if route_only:
            return

        self.failures = 0
        self.last_move = self.clock()
        active = {l.uuid for l in links}
        last = next((i for i, c in enumerate(cands) if c.uuid == self.current_uuid), None)
        start = 0 if last is None else last + 1
        order = [cands[(start + i) % len(cands)] for i in range(len(cands))]
        order = [c for c in order if c.uuid not in active or (current is not None and c.uuid == current.uuid)]
        for target in order:
            if self._occupant_works(target, links, checked):
                attempts.append({"to": target.brief(), "mode": "connection", "ok": False, "error": "a working connection is on its device"})
                continue
            restored, info, now = self.bring_up(target)
            if restored:
                self.set_current(now.uuid)
                reason = "reconnect" if current is not None and target.uuid == current.uuid else "failover"
                self._log_switch(reason, current, now, "connection", True, None, info["test_seconds"], attempts, **extra)
                self.end_down(now)
                return
            attempts.append(info)

        self.rest(cands, current, attempts, extra, checked)

    def rest(self, cands: list, current, attempts: list, extra: dict, checked: dict) -> None:
        """Nothing restored the internet: stay on the main connection and
        back off. The first cycle of an episode writes one `all_down` line
        (a failed repair); later cycles write nothing until it ends."""
        main = cands[0]
        rest_on = None
        try:
            _, _, links = self._read()
        except NMError:
            links = []
        main_now = next((l for l in links if l.uuid == main.uuid), None)
        if main_now is not None:
            self.set_route(main_now, links)
            rest_on = main_now
        elif not self._occupant_works(main, links, checked):
            restored, info, now = self.bring_up(main)
            if now is not None:
                rest_on = now
            if restored:
                self.set_current(now.uuid)
                self._log_switch("back", current, now, "connection", True, None, info["test_seconds"], attempts, **extra)
                self.end_down(now)
                return
            attempts.append(info)
        if rest_on is not None:
            self.set_current(rest_on.uuid)
        now_t = self.clock()
        if self.down is None:
            self.down = {"since": now_t, "cycles": 1, "backoff": self.cfg.all_down_backoff}
            self.log.write(
                "all_down",
                attempts=attempts,
                rest_on=rest_on.brief() if rest_on else None,
                next_try_seconds=self.cfg.all_down_backoff,
                **{"from": current.brief() if current else None},
                **extra,
            )
        else:
            self.down["cycles"] += 1
            self.down["backoff"] = min(self.down["backoff"] * 2, self.cfg.all_down_backoff_max)
        self.down["next_at"] = now_t + self.down["backoff"]

    def end_down(self, conn) -> None:
        if self.down is None:
            return
        self.log.write(
            "all_down_end",
            down_seconds=round(self.clock() - self.down["since"]),
            cycles=self.down["cycles"],
            on=conn.brief() if conn else None,
        )
        self.down = None

    def should_retry_main(self, cands: list, current: Conn) -> bool:
        """Only from a candidate fallback: a connection the operator brought
        up by hand (autoconnect off, excluded) is left alone."""
        if not any(c.uuid == current.uuid for c in cands):
            return False
        return self.clock() - self.last_move >= self.retry_interval

    def _retry_failed(self, main: Conn, **fields) -> None:
        """A failed return is not a failed repair: the fallback still works.
        The interval doubles after each failure, up to main_retry_max."""
        self.retry_failures += 1
        self.retry_interval = min(self.cfg.main_retry * 2**self.retry_failures, self.cfg.main_retry_max)
        self.log.write("main_retry", ok=False, main=main.brief(), next_retry_seconds=self.retry_interval, **fields)

    def retry_main(self, cands: list, links: list, current: Conn) -> None:
        main = cands[0]
        self.last_move = self.clock()
        main_now = next((l for l in links if l.uuid == main.uuid), None)
        if main_now is not None:
            # Two links: check the main link where it is, move only on a pass.
            r = self.check(main_now)
            if not r.ok:
                self._retry_failed(main, check=r.brief())
                return
            if self.set_route(main_now, links):
                self.set_current(main_now.uuid)
                self._log_switch("return", current, main_now, "route", True, r, 0, [])
                self.retry_failures, self.retry_interval = 0, self.cfg.main_retry
            return
        if any(l.type == main.type and l.uuid != current.uuid for l in links):
            # Its device carries another connection that is not ours to drop.
            self._retry_failed(main, error="its device carries another connection")
            return
        restored, info, now = self.bring_up(main)
        if restored:
            self.set_current(now.uuid)
            self._log_switch("return", current, now, "connection", True, None, info["test_seconds"], [])
            self.retry_failures, self.retry_interval = 0, self.cfg.main_retry
            return
        self._retry_failed(main, attempt=info)
        try:
            _, _, links = self._read()
            still = any(l.uuid == current.uuid for l in links)
        except NMError:
            still = False
        if not still:
            back_ok, back, now = self.bring_up(current)
            if back_ok:
                self.set_current(now.uuid)
                self._log_switch("back", main, now, "connection", True, None, back["test_seconds"], [info])
            else:
                # The fallback that worked did not come back: a failed repair.
                line = {**back, "reason": "back", "restored": False, "attempts": [info], "from": main.brief()}
                line.setdefault("ok", False)
                self.log.write("switch", **line)
        self.last_move = self.clock()

    # -- service loop

    def run(self, stop) -> None:
        self.log.write("start", pid=os.getpid(), config={
            "interval": self.cfg.interval,
            "failures_before_switch": self.cfg.failures_before_switch,
            "fallback_test_window": self.cfg.fallback_test_window,
            "main_retry": self.cfg.main_retry,
            "hosts": len(self.cfg.hosts),
            "hosts_required": self.cfg.hosts_required,
        })
        next_at = self.clock()
        while not stop.is_set():
            try:
                self.tick()
                self.clear("error")
            except Exception as e:  # noqa: BLE001 - keep watching; the log says why
                self.note("error", "error", error=f"{type(e).__name__}: {e}"[:300])
            next_at += self.cfg.interval
            now = self.clock()
            if next_at < now:
                next_at = now + self.cfg.interval
            stop.wait(next_at - now)
        self.log.write("stop")


# --- CLI ---------------------------------------------------------------------


def status(cfg: Config) -> int:
    nm = NM(cfg.nmcli, cfg.nmcli_timeout, cfg.connect_wait)
    conns = nm.connections()
    cands = candidates(conns, cfg.exclude)
    if not cands:
        print("no candidate connections")
        return 1
    links = traffic_links(conns, cands)
    for i, c in enumerate(cands):
        role = "main" if i == 0 else f"fallback {i}"
        act = f"active on {c.device}" if c.active else "inactive"
        print(f"{role:12} priority {c.priority:4}  {c.type:16} {act:24} {c.name}")
    for l in links:
        if not any(c.uuid == l.uuid for c in cands):
            print(f"{'other link':12} {'':13} {l.type:16} {'active on ' + l.device:24} {l.name}")
    print(f"mode: {'two links (route moves)' if len(links) >= 2 else 'one link (connection switches)'}")
    return 0


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description="Homelab network watchdog")
    ap.add_argument("--config", required=True)
    g = ap.add_mutually_exclusive_group()
    g.add_argument("--check-config", action="store_true")
    g.add_argument("--status", action="store_true")
    args = ap.parse_args(argv)
    try:
        cfg = load_config(args.config)
    except ConfigError as e:
        print(f"netwatch: config: {e}", file=sys.stderr)
        return 2
    if args.check_config:
        print("config ok")
        return 0
    if args.status:
        try:
            return status(cfg)
        except NMError as e:
            print(f"netwatch: {e}", file=sys.stderr)
            return 1

    os.umask(0o027)
    stop = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stop.set())
    signal.signal(signal.SIGINT, lambda *_: stop.set())
    wd = Watchdog(
        cfg,
        NM(cfg.nmcli, cfg.nmcli_timeout, cfg.connect_wait),
        Prober(cfg.probe_timeout, cfg.probe_attempts),
        EventLog(LOG_PATH, max_bytes=cfg.log_max_bytes),
        state=StateFile(STATE_PATH),
    )
    wd.run(stop)
    return 0


if __name__ == "__main__":
    sys.exit(main())
