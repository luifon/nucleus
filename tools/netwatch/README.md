# Homelab network watchdog

A standalone systemd system service for a Linux host that uses
NetworkManager. It needs nothing else from this repository: Python 3.11+
standard library, `nmcli`, and the files in this directory.

Every 30 s it checks the real internet through the current connection. After
3 failed checks in a row it switches to the next saved NetworkManager
connection by autoconnect priority. On a fallback it retries the main
connection every 30 min. When Ethernet and Wi-Fi are both up it moves only
the default route. It never switches away from a connection that passes its
check, and it backs off when every network fails. Each switch is one JSON
line in `/var/log/nucleus-netwatch/events.jsonl`.

```bash
# as root, on the host
./install.sh --reader-group <group>            # dry run
./install.sh --reader-group <group> --apply
python3 -I /usr/local/lib/nucleus-netwatch/netwatch.py \
  --config /etc/nucleus-netwatch/netwatch.toml --status   # read-only
```

Install steps, the acceptance test and the open risks:
[INSTALL-AND-TEST.md](INSTALL-AND-TEST.md). Tests:
`tools/tests/test-netwatch.sh` (in the repository) or
`python3 -m unittest discover -s tests` in this directory.

## Files

- `netwatch.py` — the watchdog (one file, standard library only).
- `netwatch.toml.example` — its configuration; every value shown is the
  default.
- `nucleus-netwatch.service.example` — the systemd system unit.
- `install.sh` — dry run by default, `--apply` as root.
- `tests/` — unit tests with a fake `nmcli`, fake probes and a fake clock.

## Root unit, no polkit

The service runs as root. NetworkManager authorizes root's `nmcli` calls
without a polkit rule, so no polkit rule is added (a rule that grants
`org.freedesktop.NetworkManager.*` to a user gives that user, and every
session of it, control of the network). The unit keeps only `CAP_NET_RAW` in
its capability bounding set (to bind probe sockets to a device), with
`NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`,
`PrivateDevices`, the kernel, cgroup and clock protections,
`RestrictNamespaces`, `LockPersonality`, `SystemCallArchitectures=native`,
and write access only to `/var/log/nucleus-netwatch` and its state directory
`/var/lib/nucleus-netwatch` (`StateDirectory`). Both paths are fixed in the
code, so a config cannot point the log to a path the unit may not write.

It runs from a root-owned copy (`/usr/local/lib/nucleus-netwatch/netwatch.py`)
with a root-owned configuration (`/etc/nucleus-netwatch/netwatch.toml`), so a
non-root user cannot change what it does.

## It does not stop on errors

A failed log write (full disk, missing directory, read-only path) sends the
line to stderr (the journal), and the watchdog goes on checking and
switching. The same holds for the state file and for an exception inside a
tick (logged; the next tick runs). `nmcli` output is decoded with
replacement characters, so an unusual connection name is not an error.

## The check

Every `interval` (30 s), for each probe host (default `www.google.com`,
`www.cloudflare.com`, `www.wikipedia.org`):

- DNS: an A query to the current connection's own DNS servers (from
  `nmcli device show`), on a UDP socket bound to the connection's device;
- HTTPS: a TCP connection to port 443 of the answered address, bound to the
  device, TLS with certificate and hostname verification, `HEAD /`; any HTTP
  status line passes (a captive portal fails the certificate check).

A host passes when one of `probe_attempts` (2) tries passes DNS and HTTPS. A
check passes when at least `hosts_required` (2) hosts pass, so one host down
never causes a switch. A connection without DNS servers, an `nmcli` error
while reading them, or no active candidate connection counts as a failed
check. The probes use IPv4 only.

## Candidates, links and switches

- Candidates: the saved Wi-Fi (`802-11-wireless`) and Ethernet
  (`802-3-ethernet`) connections with autoconnect on, ordered by autoconnect
  priority (highest first), then name. The first is the main connection.
  Connections with autoconnect off and those named in `exclude` are never
  brought up or given the route.
- Links: every active Wi-Fi or Ethernet connection, candidate or not. The
  current link is the one that carries the traffic; it is checked every
  interval. A link that passes its check is never switched away: a network
  connected by hand is left alone, no main retry runs from it, and no
  candidate is brought up on a device whose connection passes. Other
  connection types (bridges such as Docker's, tun devices such as
  Tailscale's, VPNs) are never checked and their route metrics are never
  changed.
- After `failures_before_switch` (3) failed checks in a row, one repair cycle
  runs:
  1. Other active links are checked where they are; the first that passes
     (and is not excluded) gets the route. No connection goes down.
  2. Then the inactive candidates after the current one (wrapping), and last
     the current one itself (a reconnect). Each is brought up with
     `nmcli connection up`, then tested every `fallback_test_every` (10 s)
     for up to `fallback_test_window` (60 s) from the moment `up` returned.
     With two links the route moves to it only after it passed. A connection
     that does not come up or fails its test leads to the next one.
  3. The first that passes ends the cycle: one `switch` line, with the
     failed tries before it in `attempts`.
- When the current connection is lost entirely (NetworkManager is cycling
  it), the watchdog remembers it, so the cycle starts after it.
- Every network failing: if nothing in the cycle restores the internet, the
  watchdog stays on the main connection (brought up again if needed, unless
  a working connection is on its device) and writes one `all_down` line. It
  then waits `all_down_backoff` (5 min) before the next full cycle, doubling
  up to `all_down_backoff_max` (1 h). Meanwhile it checks every interval, and
  a route move to another active link that passes still happens at once.
  Later cycles of the same episode write nothing; the episode ends with one
  `all_down_end` line when a check passes.
- On a fallback (a candidate that is not the main), after a passing check,
  the main connection is retried `main_retry` (30 min) after the last move.
  With one Wi-Fi card that is a switch (`reason: return`); if the main does
  not pass its test, the watchdog goes back to the fallback
  (`reason: back`). A failed retry is a `main_retry` line, and the next
  retry waits twice as long, up to `main_retry_max` (8 h); a return, or the
  main working again, resets it. A return on one Wi-Fi card drops the
  working fallback for the test. The retry is skipped when another
  (non-fallback) connection is on the main's device.
- On start the watchdog changes nothing until it has checked: a link known
  from the state file (`/var/lib/nucleus-netwatch/state.json`, the last
  connection that carried working traffic) is kept if it is still active;
  otherwise the first link in order that passes a check becomes current. A
  restart never moves the route back to a link it had moved away from.

## Two links (Ethernet and Wi-Fi)

When two or more links are active on different devices, no connection is
brought down to move traffic between them: a switch only moves the default
route, and only to a link that has just passed a check on its own device.
The device that carries the traffic gets route metric `preferred_metric`
(50) and the others `other_metric` (1000), 1001, … (the others are set
first and the preferred last, so a failure part-way never leaves two devices
at 50), through `nmcli device modify <dev> ipv4.route-metric …
ipv6.route-metric …`, which changes the active connection only and is never
written to the profile. When the set of links changes (a cable plugged in, a
reactivation), the metrics are applied again for the current connection,
after it passed a check, and logged as a `route` event. A failing
`device modify` is logged once and retried each tick. A newly plugged
higher-priority link takes the traffic at the next main retry, not at once.

## The events log

`/var/log/nucleus-netwatch/events.jsonl`. The directory is
`root:<reader group>` 2750 (setgid, so the file gets the group); the file is
created 0640. Each line is one JSON object, written with `O_APPEND` and
fsynced.

| field | always | meaning |
|---|---|---|
| `v` | yes | format version, 1 |
| `ts` | yes | UTC, `YYYY-MM-DDTHH:MM:SSZ` |
| `event` | yes | `start`, `stop`, `switch`, `all_down`, `all_down_end`, `route`, `main_retry`, `nm_error`, `no_candidates`, `state_error`, `error`, `log_full` |

- `switch` (one line per repair that moved the traffic, written after its
  test): `reason` (`failover`, `reconnect`, `return`, `back`), `from` and
  `to` (`name`, `uuid`, `type`, `device`; `from` may be null), `mode`
  (`connection`: brought up with nmcli; `route`: only the default route
  moved), `ok`, `restored`, `test_seconds` (from the end of `up`),
  `test_check` (`passed`, `of`; null when the test result is not kept),
  `attempts` (the tries of the same cycle that failed, each with `to`,
  `mode`, `ok`, `restored`, `error`, `test_seconds`), and for a failover
  `failures` and `failed_check`. `restored` is true except for a `back`
  after a failed return that could not bring the working fallback back.
- `all_down`: `from`, `attempts`, `rest_on`, `next_try_seconds`, `failures`,
  `failed_check`. `all_down_end`: `down_seconds`, `cycles`, `on`.
- A `switch` with `restored: true` is a successful repair; an `all_down`
  line, or a `switch` with `restored: false`, is a failed repair.
  `main_retry` is not a repair.
- `route`: `reason: links`, `to`, `links`, and `ok: false` with `error` when
  `device modify` failed. `main_retry`: `ok: false`, `main`,
  `next_retry_seconds`, and `check` or `attempt`.
- `nm_error`, `no_candidates`, `state_error`, `error` and a failed `route`
  are written once while they repeat (identical consecutive lines are
  dropped; a different line or the condition clearing writes again).
- The file is not rotated, so a reader that keeps a byte offset needs no
  rotation handling. Past `log_max_bytes` (8 MiB) only `switch`, `all_down`
  and `all_down_end` lines are still written, after one `log_full` line; the
  other lines go to the journal.
- The switch line is written after the test, so a switch interrupted by a
  crash of the watchdog leaves no line; the restart writes a `start` line.
