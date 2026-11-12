# systemd units (Linux machines)

The Linux counterparts of the launchd plists (ADR-047 §4). Every
`nucleus-<job>.service.example` (and `.timer.example`) here that starts with
`# GENERATED from tools/jobs.toml` is generated from the jobs manifest — the
same entry that generates `tools/launchd/<job>.plist.example`, so the two
platforms cannot drift:

```bash
./target/release/nucleus deploy units write   # after editing tools/jobs.toml
./target/release/nucleus deploy units check   # exit 1 on drift (cargo test -p deploy runs it too)
```

Never edit a generated template by hand.

## Install (user units, as the worker user)

```bash
./tools/systemd/install.sh --dry-run   # what would change
./tools/systemd/install.sh             # render into ~/.config/systemd/user, enable, start
sudo loginctl enable-linger "$USER"    # once: the jobs run without a login
./tools/systemd/check.sh               # PASS / WARN / FAIL per unit
```

`install.sh` reads `NUCLEUS_MACHINE_ROLE` from `.env` (`control` on the
homelab, `node` on a Linux node) and installs only that role's jobs; an
installed unit of another role, or one whose template is gone, is stopped,
disabled and removed. A scheduled job is enabled through its timer, a
resident one through its service. `__USER_HOME__` and `__TZ__` (from
`NUCLEUS_TZ`, else the system zone) are substituted. Every unit sets `PATH`
and `NUCLEUS_CLAUDE_BIN` (CLAUDE.md Rule 5 applies to systemd as it does to
launchd).

`check.sh --alert` is the ADR-024 condition of the heartbeat's
`homelab-services` watcher: silent and exit 1 when everything passes,
`{"context":"…"}` and exit 0 when something fails.

The ADR-043 update window manages the installed `nucleus-*` user units that
have a template here (`[generations] service_check = ["tools/systemd/check.sh",
"--since", "{since}"]` on Linux).

## Hand-written system units

| Template | Purpose |
|---|---|
| `nucleus-backup-offsite.service.example`, `.timer.example` | *System* units on the homelab: `nucleus backup offsite run`, the nightly off-site copy (ADR-039 amendment), as the broker's registered value consumer. Uses `__CONSUMER_USER__`. |
| `backup-offsite.toml.example` | That job's configuration (`/etc/nucleus-backup/offsite.toml`, root-owned). |

Other system units of the final layout live with their tools:
`tools/deploy/nucleus-signer.service.example` (the signer broker). The
dashboard's Caddy on the homelab is the machine's existing `caddy.service`
with one site file from `tools/caddy/install.sh`, not a unit of Nucleus's.
