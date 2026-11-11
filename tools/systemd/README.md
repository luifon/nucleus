# systemd user units (Linux nodes)

Linux counterparts of the launchd plists in `tools/launchd/` (ADR-047 §4:
"launchd plists become systemd units on Linux"). Templates use
`__USER_HOME__`, substituted when the unit is rendered; nothing here is
installed automatically.

| Template | Purpose |
|---|---|
| `nucleus-node.service.example` | `nucleus node serve`, the node daemon (ADR-047 stage 2). Starts only with `[nodes] enabled = true` and a tailnet `[nodes] bind`. |

Render and enable steps are in the header of each template. Every unit sets
`PATH` and `NUCLEUS_CLAUDE_BIN` explicitly (CLAUDE.md Rule 5 applies to
systemd as it does to launchd).
