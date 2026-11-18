# Network watchdog: install, acceptance test, uninstall

For a Linux host that uses NetworkManager, has no keyboard or screen, and
is reached remotely over its internet connection. Every step that can change
the network is marked **CHANGES THE NETWORK** and is preceded by a safety
timer that undoes the change without any later command. All other steps
only read.

Placeholders (fill them from section 2):

| placeholder | meaning |
|---|---|
| `<main-connection>` | NetworkManager name of the main connection (the one that should carry the traffic) |
| `<fallback-connection>` | name of the connection the watchdog should switch to first |
| `<fallback-ssid>` | Wi-Fi network name (SSID) of `<fallback-connection>`, if it is Wi-Fi |
| `<main-device>` | device of the main connection, for example a `wlp…` or `enp…` name |
| `<main-ipv4>` | IPv4 address of the main connection on `<main-device>`, without the prefix length |
| `<reader-group>` | an existing group, not `root`, whose members may read the events log |

Run every command as root (`su -` or `sudo -i`). Run the session inside
`tmux` or `screen`, so a short loss of the connection during a test does not
stop a command that is running.

## 1. Requirements

- Linux with systemd and NetworkManager; `nmcli` at `/usr/bin/nmcli` (or set
  `nmcli` in the config).
- `/usr/bin/python3` 3.11 or later (the script uses `tomllib`).
- `getent`, `sha256sum`, `install`, `diff` (used by `install.sh`).
- For the acceptance test: `nft` and a kernel with the nftables
  `socket cgroupv2` match (Linux 5.13 or later), or `iptables` with the
  `cgroup` match (section 6.7).

Nothing else from this repository is needed: copy only `tools/netwatch/`.

## 2. Read the host first (read-only)

```bash
python3 --version
nmcli --version
systemctl is-active NetworkManager

# Saved connections, their autoconnect setting and priority, and which is active.
nmcli -f NAME,UUID,TYPE,AUTOCONNECT,AUTOCONNECT-PRIORITY,DEVICE,STATE connection show

# Active connections and devices.
nmcli -t -f NAME,TYPE,DEVICE connection show --active
nmcli device status

# Which device carries the default route now (the lowest metric wins).
ip -4 route show default

# The main link's address and the DNS servers the watchdog will query.
nmcli -f IP4.ADDRESS,IP4.GATEWAY,IP4.DNS device show <main-device>

# Wi-Fi networks in range (is the fallback visible, and with which signal?).
nmcli -f IN-USE,SSID,SIGNAL,SECURITY device wifi list

# Clock: TLS checks fail while the clock is wrong (section 8).
timedatectl

# How remote access reaches the host (for example a VPN such as Tailscale).
ip -br link
```

Decide from this output:

1. **Candidates.** The watchdog uses only saved Wi-Fi and Ethernet
   connections with `AUTOCONNECT` = `yes`. Every other connection type
   (bridges, VPNs, tun devices) is ignored.
2. **The main connection** is the candidate with the highest
   `AUTOCONNECT-PRIORITY` (ties: by name). If the one that should be the main
   does not have the highest priority, raise it. This edits the saved
   profile only; it does not reconnect the active connection:

   ```bash
   nmcli connection modify <main-connection> connection.autoconnect-priority 100
   nmcli connection modify <fallback-connection> connection.autoconnect-priority 50
   ```

3. **The switch order** is the priority order after the main. Give each
   fallback a distinct priority in the order you want.
4. **Exclusions.** A saved network that must never be used by the watchdog
   (a network without internet, a metered hotspot) goes in `exclude` by name
   or UUID, or gets `connection.autoconnect no`.
5. **Mode.** If only one Wi-Fi or Ethernet connection is active at a time,
   the watchdog switches connections (`nmcli connection up`): on one Wi-Fi
   card, a switch drops the current Wi-Fi network for up to about 2 minutes.
   If two are active on different devices (Ethernet and Wi-Fi), it only
   moves the default route between them.
6. **Remote access over the fallback.** Confirm that the remote access path
   you use works when the host is on `<fallback-connection>`, because after a
   failover the host stays there until the main retry (30 min by default)
   succeeds.

## 3. Copy and fill the config

On the machine with the repository, copy the directory and record the
hashes:

```bash
tar -C tools -czf netwatch.tar.gz netwatch
sha256sum tools/netwatch/netwatch.py tools/netwatch/nucleus-netwatch.service.example \
  tools/netwatch/netwatch.toml.example          # on macOS: shasum -a 256 …
```

Transfer `netwatch.tar.gz` to the host by any means, then as root on the
host:

```bash
install -d -o root -g root -m 0700 /root/netwatch-src
tar -C /root/netwatch-src --strip-components=1 --no-same-owner -xzf netwatch.tar.gz
chown -R root:root /root/netwatch-src
sha256sum /root/netwatch-src/netwatch.py /root/netwatch-src/nucleus-netwatch.service.example \
  /root/netwatch-src/netwatch.toml.example      # must equal the hashes above
```

Create the config before the install, so `install.sh` keeps it:

```bash
install -d -o root -g root -m 0755 /etc/nucleus-netwatch
install -o root -g root -m 0644 /root/netwatch-src/netwatch.toml.example /etc/nucleus-netwatch/netwatch.toml
```

Edit `/etc/nucleus-netwatch/netwatch.toml`. The example shows every key with
its default; normally only these change:

- `exclude = ["<excluded-connection>"]` — from section 2, item 4.
- `nmcli` — only if `nmcli` is not at `/usr/bin/nmcli`.
- `hosts` — keep at least two hosts run by different operators that answer
  HTTPS with a valid certificate; `hosts_required` must stay below the
  number of hosts, so one host down does not cause a switch.

Check it:

```bash
python3 -I /root/netwatch-src/netwatch.py --config /etc/nucleus-netwatch/netwatch.toml --check-config
# config ok
```

## 4. Pre-install checks (read-only)

### 4.1 The candidate list

```bash
python3 -I /root/netwatch-src/netwatch.py --config /etc/nucleus-netwatch/netwatch.toml --status
```

Expected: a line `main …  active on <main-device>  <main-connection>`, one
line per fallback in the order you chose, and a `mode:` line that matches
section 2, item 5. An error such as `unexpected connection line` means this
NetworkManager does not accept the field list: stop here.

### 4.2 The check, without the unit's restrictions

This runs the watchdog's own check once on every active link and changes
nothing.

```bash
install -d -o root -g root -m 0700 /run/netwatch-precheck
install -m 0600 /root/netwatch-src/netwatch.py /run/netwatch-precheck/netwatch.py
install -m 0600 /etc/nucleus-netwatch/netwatch.toml /run/netwatch-precheck/netwatch.toml
cat > /run/netwatch-precheck/probe.py <<'EOF'
import sys
sys.path.insert(0, "/run/netwatch-precheck")
import netwatch as n
cfg = n.load_config("/run/netwatch-precheck/netwatch.toml")
nm = n.NM(cfg.nmcli, cfg.nmcli_timeout, cfg.connect_wait)
conns = nm.connections()
links = n.traffic_links(conns, n.candidates(conns, cfg.exclude))
if not links:
    print("no active Wi-Fi or Ethernet link"); sys.exit(1)
p = n.Prober(cfg.probe_timeout, cfg.probe_attempts)
bad = 0
for l in links:
    servers = nm.dns_servers(l.device)
    r = p.check(l.device, servers, cfg.hosts, cfg.hosts_required)
    bad += not r.ok
    print(f"{l.name} on {l.device}: DNS {servers}: {'PASS' if r.ok else 'FAIL'} "
          f"{r.passed}/{r.total} {r.errors}")
sys.exit(1 if bad else 0)
EOF
python3 -I /run/netwatch-precheck/probe.py
```

Expected: `PASS 3/3` (or at least `hosts_required`) on every link. A `FAIL`
while the internet works means the watchdog would switch away from a working
network after install. Do not install; read section 8 (resolver and local DNS
server items).

### 4.3 The check, with the unit's restrictions

The same probe under the restrictions of `nucleus-netwatch.service.example`.
It shows whether `nmcli` reaches NetworkManager over D-Bus and whether the
probes work with the unit's capability set.

```bash
systemd-run --wait --pipe --collect --unit=netwatch-precheck \
  -p CapabilityBoundingSet=CAP_NET_RAW -p NoNewPrivileges=yes \
  -p ProtectSystem=strict -p ProtectHome=yes -p PrivateTmp=yes \
  -p "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6" -p PrivateDevices=yes \
  -p ProtectKernelTunables=yes -p ProtectKernelModules=yes -p ProtectKernelLogs=yes \
  -p ProtectControlGroups=yes -p ProtectClock=yes -p ProtectHostname=yes \
  -p RestrictNamespaces=yes -p RestrictRealtime=yes -p RestrictSUIDSGID=yes \
  -p LockPersonality=yes -p SystemCallArchitectures=native -p UMask=0027 \
  /usr/bin/python3 -I /run/netwatch-precheck/probe.py
rm -r /run/netwatch-precheck
```

Expected: the same `PASS` lines as in 4.2. If 4.2 passes and 4.3 fails, the
unit's restrictions block the watchdog on this host: do not install.

### 4.4 Two links only: the route-metric change

Skip this when only one link is active. With two links, the watchdog runs
`nmcli device modify <dev> ipv4.route-metric … ipv6.route-metric …` at its
first passing check after start. Test it once by hand on the link that does
**not** carry the remote access, so a drop of that link does not cut the
session. **CHANGES THE NETWORK** (the route metric of one link, until that
connection is activated again):

```bash
nmcli device status                                  # note <other-device>
nmcli device modify <other-device> ipv4.route-metric 1000 ipv6.route-metric 1000
nmcli device status                                  # still "connected"
ip -4 route show default                             # <other-device> now has metric 1000
```

If `<other-device>` disconnected, do not install.

## 5. Install

### 5.1 Dry run

```bash
cd /root/netwatch-src
./install.sh --reader-group <reader-group>
```

It prints every file with its SHA-256 (compare with section 3), the diff of
any file it would replace, and every command, and changes nothing.

### 5.2 Guard timer, then apply — **CHANGES THE NETWORK**

The service starts as soon as `--apply` ends, and from then on it can switch
networks. Start a guard first: if you do not cancel it within 20 minutes, it
stops the watchdog and brings the main connection back up if it is not
active.

```bash
systemd-run --unit=netwatch-install-guard --on-active=20min \
  /bin/sh -c 'systemctl stop nucleus-netwatch.service; nmcli -t -f NAME connection show --active | grep -Fqx "<main-connection>" || nmcli connection up "<main-connection>"'
systemctl list-timers netwatch-install-guard.timer   # must show the timer; if not, stop here

./install.sh --reader-group <reader-group> --apply
```

### 5.3 Checks after install

```bash
systemctl status nucleus-netwatch.service           # active (running)
cat /var/log/nucleus-netwatch/events.jsonl          # one "start" line
sleep 90
cat /var/lib/nucleus-netwatch/state.json            # {"v": 1, "current": "<uuid of the main>"}
python3 -m json.tool --json-lines /var/log/nucleus-netwatch/events.jsonl
journalctl -u nucleus-netwatch.service --since -5min
```

Expected:

- `state.json` names the UUID of `<main-connection>`. It is written only
  after a check passed inside the unit, so it proves that the probes and
  `nmcli` work under the unit's restrictions.
- The log has `start` and, with two links, one `route` line. It has no
  `nm_error`, `error`, `switch` or `all_down` line.
- The default route is unchanged (`ip -4 route show default`).

Wait 5 more minutes and look at the log again. A passing check writes
nothing, so a log that still has only `start` (and `route`) is correct.
Then cancel the guard:

```bash
systemctl stop netwatch-install-guard.timer
systemctl list-timers netwatch-install-guard.timer  # 0 timers listed
```

If anything in this section is wrong, let the guard run, or run its command
by hand now, then read section 8 for the likely causes.

## 6. Acceptance test: a switch without losing the host

### 6.1 Method

The test makes the watchdog's own checks fail on the main link, and nothing
else:

- an nftables rule drops output packets that come from a process in the
  watchdog's cgroup (`system.slice/nucleus-netwatch.service`) **and** have
  the main link's source address `<main-ipv4>`. SSH, the VPN, NetworkManager
  and every other process are not affected; the watchdog's checks on the
  fallback (another source address) are not affected;
- the rule lives in its own table `inet netwatch_test`, in memory only (a
  reboot also removes it);
- a systemd timer that deletes that table is started **before** the rule is
  added. It runs after 8 minutes even if the session is lost and no later
  command runs;
- a second timer at 25 minutes brings `<main-connection>` up if the host has
  no internet by then, in case the watchdog itself fails.

For the test only, `main_retry` is lowered to 600 s, so the return to the
main connection happens within the test instead of 30 minutes later.

Limits of the method:

- If `<fallback-connection>` gives the host the same IPv4 address as the
  main, the rule also blocks the checks on the fallback. The test then ends
  in `all_down` instead of `switch`; the timer still removes the rule and the
  host returns to the main. Check the fallback network's address range in
  section 2 if you know it.
- `socket cgroupv2` binds the rule to the service's cgroup when the rule is
  loaded. If the service restarts during the test, the rule stops matching
  and the test shows no switch. That is safe; repeat the test.

### 6.2 Checks before

```bash
systemctl is-active nucleus-netwatch.service                 # active
cat /var/lib/nucleus-netwatch/state.json                     # current = main UUID
nmcli -t -f NAME,DEVICE connection show --active             # <main-connection> on <main-device>
ip -4 -o addr show dev <main-device>                         # note <main-ipv4>
nmcli -f IN-USE,SSID,SIGNAL device wifi list | grep -F "<fallback-ssid>"
nft list table inet netwatch_test 2>&1                       # must fail: no such table
systemctl list-timers 'netwatch-test-*' --all                # 0 timers listed
wc -l /var/log/nucleus-netwatch/events.jsonl                 # note the line count <n0>
command -v curl nft systemd-run                              # all three present (the rescue timer uses curl)
```

### 6.3 Shorten the main retry for the test

```bash
cp -p /etc/nucleus-netwatch/netwatch.toml /root/netwatch.toml.before-test
# set main_retry = 600 in /etc/nucleus-netwatch/netwatch.toml (main_retry_max stays 28800)
python3 -I /usr/local/lib/nucleus-netwatch/netwatch.py --config /etc/nucleus-netwatch/netwatch.toml --check-config
systemctl restart nucleus-netwatch.service
sleep 60
cat /var/lib/nucleus-netwatch/state.json                     # still the main UUID
```

### 6.4 Start the timers, then add the rule — **CHANGES THE NETWORK**

Run these lines in this order. If a line fails, do not run the next one;
the timers already started remove what was added.

```bash
CG="$(systemctl show -p ControlGroup --value nucleus-netwatch.service)"   # /system.slice/nucleus-netwatch.service
echo "$CG"

# 1. Removal timer for the rule (8 min). Started before the rule exists.
systemd-run --unit=netwatch-test-undo --on-active=8min /usr/sbin/nft delete table inet netwatch_test

# 2. Last-resort timer (25 min): bring the main up if there is no internet.
systemd-run --unit=netwatch-test-rescue --on-active=25min /bin/sh -c \
  'curl -fsS -m 10 -o /dev/null https://www.cloudflare.com || nmcli connection up "<main-connection>"'

# 3. Both timers must be listed before the next step.
systemctl list-timers 'netwatch-test-*'

# 4. The rule.
nft add table inet netwatch_test
nft add chain inet netwatch_test out '{ type filter hook output priority 0; policy accept; }'
nft add rule inet netwatch_test out ip saddr <main-ipv4> socket cgroupv2 level 2 '"system.slice/nucleus-netwatch.service"' counter drop
nft list table inet netwatch_test
date -u +%FT%TZ                                              # note <t0>
```

`level 2` matches the second level of the cgroup path that `$CG` printed;
if `$CG` has a different path, use its level and path.

(If `nft` is at another path, use the output of `command -v nft` in step 1.)

### 6.5 What happens and what to read

On one Wi-Fi card the session may stop for up to about 2 minutes during
the switch and again during the return; reconnect and continue.

```bash
nft list table inet netwatch_test                            # counter > 0: the checks are dropped
tail -f /var/log/nucleus-netwatch/events.jsonl
```

Expected timeline from `<t0>`:

| time | event |
|---|---|
| about 1.5–3 min | 3 failed checks in a row; nothing is written for them |
| about 2–5 min | one `switch` line: `"reason": "failover"`, `"from"` = `<main-connection>`, `"to"` = `<fallback-connection>`, `"mode": "connection"` (one link) or `"route"` (two links), `"ok": true`, `"restored": true`, `"failures": 3`, `"failed_check": {"passed": 0, "of": 3}`, `"test_check": {"passed": 3, "of": 3}` (or at least `hosts_required`) |
| 8 min | the undo timer deletes the table (`nft list table inet netwatch_test` fails) |
| about 10 min after the switch | one `switch` line: `"reason": "return"`, `"from"` = `<fallback-connection>`, `"to"` = `<main-connection>`, `"restored": true` |

Other lines that can appear and what they mean:

- `"reason": "failover"` with `attempts` listing failed tries: a candidate
  before the one that worked did not come up or failed its test.
- `all_down` then `all_down_end`: no candidate passed (for example the
  fallback had the same address, see 6.1, or no internet). The watchdog
  stayed on the main; `all_down_end` follows after the timer removed the
  rule. The switch was not proven; find the cause and repeat.
- `main_retry` with `"ok": false`: the return failed its test and the
  watchdog went back to the fallback (`"reason": "back"`). The next retry is
  in 20 minutes. If the rule is already removed, this means the main
  connection has a real problem.

### 6.6 Checks after

When the `return` line is written (or after 25 minutes at most):

```bash
nft list table inet netwatch_test 2>&1                       # must fail: no such table
systemctl list-timers 'netwatch-test-*' --all                # the undo timer has run
nmcli -t -f NAME,DEVICE connection show --active             # <main-connection> on <main-device>
ip -4 route show default                                     # through <main-device>
cat /var/lib/nucleus-netwatch/state.json                     # current = main UUID
tail -n +$((<n0> + 1)) /var/log/nucleus-netwatch/events.jsonl | python3 -m json.tool --json-lines
```

Restore the config and cancel the remaining timer:

```bash
install -o root -g root -m 0644 /root/netwatch.toml.before-test /etc/nucleus-netwatch/netwatch.toml
python3 -I /usr/local/lib/nucleus-netwatch/netwatch.py --config /etc/nucleus-netwatch/netwatch.toml --check-config
systemctl restart nucleus-netwatch.service
systemctl stop netwatch-test-rescue.timer 2>/dev/null
systemctl list-timers 'netwatch-test-*' --all                # 0 timers listed
rm /root/netwatch.toml.before-test
```

The test passed when the log shows the `failover` switch to
`<fallback-connection>` with `"restored": true`, then the `return` switch to
`<main-connection>` with `"restored": true`, and the checks above match.

### 6.7 iptables instead of nftables

If `nft` lacks `socket cgroupv2`, the same rule with iptables (the timer
command must name exactly the same rule):

```bash
RULE='-s <main-ipv4> -m cgroup --path system.slice/nucleus-netwatch.service -j DROP'
systemd-run --unit=netwatch-test-undo --on-active=8min /bin/sh -c "iptables -D OUTPUT $RULE"
# + the rescue timer of 6.4 step 2, then check both timers are listed
iptables -I OUTPUT $RULE
iptables -L OUTPUT -v -n | head
```

## 7. Uninstall

```bash
systemctl disable --now nucleus-netwatch.service
rm /etc/systemd/system/nucleus-netwatch.service
systemctl daemon-reload
rm -r /usr/local/lib/nucleus-netwatch /etc/nucleus-netwatch
rm -r /var/lib/nucleus-netwatch                 # the state file (optional)
rm -r /var/log/nucleus-netwatch                 # the events log (optional)
rm -r /root/netwatch-src
```

Stopping the watchdog does not change the network: the host stays on the
connection it is on. If that is a fallback, bring the main back with
`nmcli connection up <main-connection>` (on one Wi-Fi card this drops the
fallback for a short time). Route metrics set with `nmcli device modify`
stay until each connection is activated again or the host reboots.

## 8. Open items and what they mean for this install

### Not tested before this install

These were never run against a real NetworkManager; the build used only a
fake `nmcli`.

- **The field list of `nmcli connection show`**
  (`NAME,UUID,TYPE,AUTOCONNECT,AUTOCONNECT-PRIORITY,DEVICE,STATE,ACTIVE-PATH`).
  Checked by section 4.1. If this NetworkManager rejects it, the watchdog
  writes `nm_error` and does nothing.
- **`nmcli device modify … ipv4.route-metric` without dropping the link.**
  Matters only with two active links. Checked by section 4.4 on the link
  that does not carry remote access; the watchdog runs it at its first
  passing check after start.
- **The unit's capability set and restrictions** (that `nmcli` reaches
  NetworkManager over D-Bus with `PrivateDevices`, `RestrictNamespaces` and
  the unit's address families, and that the device-bound probes work with
  only `CAP_NET_RAW`). Checked by section 4.3 before install and by
  `state.json` in section 5.3 after.
- **Which resolver the host uses.** The watchdog sends its DNS queries to
  the DNS servers NetworkManager lists for the device (normally from DHCP),
  not to systemd-resolved's global DNS, a VPN's DNS (for example Tailscale
  MagicDNS) or `/etc/resolv.conf`. If those servers do not answer public
  names, every check fails while the internet works, and the watchdog
  switches away from a working network. Section 4.2 shows the servers and
  the result.
- **A DNS server on the host itself.** A query bound to `<main-device>` to
  an address of the host itself (a local DNS server announced by DHCP) may
  not be delivered. Same effect and same check as the previous item.

### Left from the review (not fixed)

- **IPv6-only networks.** The probes resolve A records and connect over
  IPv4. A fallback that gives only IPv6 (or NAT64) fails every check and is
  never used; if the main is IPv6-only, the watchdog ends in `all_down` and
  backs off (5 min doubling to 1 h) with no swap loop. For this install:
  every candidate must provide IPv4.
- **A wrong clock.** TLS certificate checks fail until NTP corrects the
  clock. After a long power-off with a dead clock battery, the first
  minutes after boot can cost one `all_down` episode, during which the
  watchdog tries every candidate once (each try drops the current Wi-Fi on
  one card) and then stays on the main. For this install: check that
  `timedatectl` shows `System clock synchronized: yes` and NTP active.
- **A main connection that is out of range or has no cable is not
  skipped.** From a fallback the watchdog still retries it: every 30 min,
  then doubling up to 8 h. On one Wi-Fi card each retry drops the working
  fallback for up to about 2 minutes (`connect_wait` 45 s plus the 60 s
  test). For this install: expect short losses of remote access a few times
  a day while the main is unavailable.
- **The installed files come from a directory that another user might
  write.** `install.sh` prints the SHA-256 of each file and a diff against
  the installed copy, and installs from a private copy of what it hashed;
  it does not verify the source against git. For this install: install only
  from the root-owned `/root/netwatch-src` of section 3 and compare its
  hashes with the ones taken from the repository.

### Other actors that change the network

The watchdog assumes it is the only process that switches networks. No
other script, timer or service on the host should run `nmcli connection up`
or change route metrics; two actors can undo each other's switches.
NetworkManager's own autoconnect still runs: when the main disappears
entirely, NetworkManager may connect another saved network before the
watchdog acts, and the watchdog then keeps it if it passes its check.
