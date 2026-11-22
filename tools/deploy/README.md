# Deploying Nucleus nodes

ADR-049 replaces the fixed control plane and its manual transfer. Every
node has its own settings, keys, device and secrets; the current primary
is selected through the decider and the takeover protocol. Do not copy a
WhatsApp device or dashboard secrets between nodes.

`nucleus.homelab.toml.example` and `nucleus.mac.toml.example` describe
machine capabilities and placement. The node daemon, signer broker,
per-machine pins, vault sync and tailnet restrictions of ADR-047 remain.
`setup-signer-user.sh` and `install-node-binary.sh` print a plan by default;
read it before their explicit `--apply` root step. A test instance uses its
own safe prefix and OS identity as those tools require.

## Jobs

Edit `tools/jobs.toml`, then run `nucleus deploy units write` in this
checkout. `nucleus deploy units check` verifies committed templates;
`nucleus deploy units list [--units]` lists every job. The `swarm` key says
whether a job acts only on the primary or runs on every node. The platform
installers install every supported template and prune only orphan jobs;
there is no role filter or transfer-state query. Check `--dry-run` first.
The user manager must be reachable on Linux; linger keeps its jobs alive
after logout. `tools/systemd/check.sh` reports disabled jobs as failures.
The daily bot recycle respects intentionally disabled jobs on both systems.

Every node with `NUCLEUS_PUBLIC_URL` serves its own dashboard over its
private-network Caddy site, including workers. A logins site and additional
sites are selected by their own settings. No configured site means exit 3
and keeps any existing configuration and service; use explicit uninstall
to remove them. No public dashboard tunnel is added.

## Existing instances

See **Package S8 / changes for a live instance** in
`docs/ADR-049-implementation-notes.md`. A leftover obsolete deployment file
refuses startup with `LegacyMoveState`, naming the file. A still-set
`NUCLEUS_MACHINE_ROLE` in `.env` or the process environment refuses install
and start with `LegacyMachineRole`; remove it after checking the actual
writer, since swarm-off machines run all control jobs. The old export
folder `memory/moved-out/` stays denied to sessions until privately archived
and removed. Check the actual
writer and data, archive old private exports outside session-readable
folders, and only then remove the named file by hand. There is no automatic
cleanup or old transfer command. Keep the live rollout interlock closed
until the S14 acceptance runs and operator procedure are complete; this
package neither installs services nor authorizes a second live writer.

## Notifications and status

Open `/swarm` on each node for its local permit and the last signed reports.
The current primary sends the keyed operator notices; a worker reports its
problems. On the primary dashboard's settings page, enable phone push once
per phone. The F11 phone/private-network check remains an operator step in
Package S13's notes. All secrets and off-site backup settings are local to
the instance; a node runs or reports the off-site job only when its own
configuration supplies it.
