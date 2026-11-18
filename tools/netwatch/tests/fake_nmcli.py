#!/usr/bin/env python3
"""Fake nmcli for the watchdog tests. Never touches a real network.

State in the JSON file named by $FAKE_NM_STATE:
  {"devices": {"<dev>": "<connection type>"},
   "conns": [{"name", "uuid", "type", "autoconnect", "priority",
              "device", "state", "active_path"}],
   "dns": {"<dev>": ["<server>", ...]},
   "up_fails": ["<uuid>", ...],          # `connection up` fails for these
   "metrics": {"<dev>": <metric>},       # written by `device modify`
   "modify_fails": ["<dev>", ...],       # `device modify` fails for these
   "next_path": <int>}
Every call is appended to $FAKE_NM_STATE.calls (one JSON array per line).
"""

import json
import os
import sys

STATE = os.environ["FAKE_NM_STATE"]


def esc(v: str) -> str:
    return v.replace("\\", "\\\\").replace(":", "\\:")


def main(argv):
    with open(STATE) as f:
        st = json.load(f)
    with open(STATE + ".calls", "a") as f:
        f.write(json.dumps(argv) + "\n")

    args = list(argv)
    while args and args[0] in ("-t", "-e", "-f", "--wait"):
        a = args.pop(0)
        if a in ("-e", "-f", "--wait"):
            args.pop(0)

    if args[:2] == ["connection", "show"]:
        for c in st["conns"]:
            row = [
                c["name"], c["uuid"], c["type"], "yes" if c.get("autoconnect", True) else "no",
                str(c["priority"]), c.get("device", ""), c.get("state", ""), c.get("active_path", ""),
            ]
            line = ":".join(esc(x) for x in row)
            if "name_bytes_hex" in c:  # a name that is not UTF-8
                line = line.replace(esc(c["name"]), "\x00", 1)
                raw = line.encode().replace(b"\x00", bytes.fromhex(c["name_bytes_hex"]))
                sys.stdout.flush()
                sys.stdout.buffer.write(raw + b"\n")
                sys.stdout.buffer.flush()
                continue
            print(line)
        return 0

    if args[:2] == ["device", "show"]:
        dev = args[2]
        n4 = n6 = 0
        for s in st.get("dns", {}).get(dev, []):
            if ":" in s:  # nmcli -t escapes the colons of an IPv6 address
                n6 += 1
                print(f"IP6.DNS[{n6}]:{esc(s)}")
            else:
                n4 += 1
                print(f"IP4.DNS[{n4}]:{s}")
        return 0

    if args[:3] == ["connection", "up", "uuid"]:
        uuid = args[3]
        conn = next((c for c in st["conns"] if c["uuid"] == uuid), None)
        if conn is None:
            print("Error: unknown connection", file=sys.stderr)
            return 10
        if uuid in st.get("up_fails", []):
            # NetworkManager takes the device down while it tries.
            dev = next((d for d, t in st["devices"].items() if t == conn["type"]), None)
            for c in st["conns"]:
                if c.get("device") == dev:
                    c.update(device="", state="", active_path="")
            save(st)
            print("Error: Connection activation failed: no network with that SSID", file=sys.stderr)
            return 4
        dev = next((d for d, t in st["devices"].items() if t == conn["type"]), None)
        if dev is None:
            print("Error: no suitable device", file=sys.stderr)
            return 4
        for c in st["conns"]:
            if c.get("device") == dev:
                c.update(device="", state="", active_path="")
        st["next_path"] = st.get("next_path", 100) + 1
        conn.update(device=dev, state="activated", active_path=f"/ac/{st['next_path']}")
        save(st)
        return 0

    if args[:2] == ["device", "modify"]:
        dev = args[2]
        if dev in st.get("modify_fails", []):
            print("Error: failed to reapply connection", file=sys.stderr)
            return 1
        kv = dict(zip(args[3::2], args[4::2]))
        st.setdefault("metrics", {})[dev] = int(kv["ipv4.route-metric"])
        save(st)
        return 0

    print(f"fake nmcli: unsupported {argv}", file=sys.stderr)
    return 2


def save(st):
    with open(STATE, "w") as f:
        json.dump(st, f)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
