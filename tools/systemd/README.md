# systemd user units (Linux nodes)

Linux counterparts of the launchd plists in `tools/launchd/` (ADR-047 §4:
"launchd plists become systemd units on Linux"). Templates use
`__USER_HOME__`, substituted when the unit is rendered; nothing here is
installed automatically.

| Template | Purpose |
|---|---|
| `nucleus-node.service.example` | `nucleus node serve`, the node daemon (ADR-047 stage 2). Starts only with `[nodes] enabled = true` and a tailnet `[nodes] bind`. |
| `nucleus-backup-offsite.service.example`, `.timer.example` | *System* units on the homelab: `nucleus backup offsite run`, the nightly off-site copy (ADR-039 amendment), as the broker's registered value consumer. Uses `__CONSUMER_USER__`, not `__USER_HOME__`. |
| `backup-offsite.toml.example` | That job's configuration (`/etc/nucleus-backup/offsite.toml`, root-owned). |

Render and enable steps are in the header of each template. Every unit sets
`PATH` and `NUCLEUS_CLAUDE_BIN` explicitly (CLAUDE.md Rule 5 applies to
systemd as it does to launchd).
