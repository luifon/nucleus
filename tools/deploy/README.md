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

## The decider

The decider (ADR-049 §2.2) runs on a public server that also runs other
services; that server's own web server keeps ports 80 and 443 and is never
touched. The decider gets its own TLS front (a second Caddy process, its
own user and unit) on its own port, and its certificate is issued on
another machine of the operator that already holds the DNS provider's token
(the token never reaches the public server). Design, threat notes and the
needs-you line: `docs/ADR-049-implementation-notes.md`, "The decider's
installation". Both scripts print their plan by default; `--apply` runs it
as root, and can be run again after a failure at any step.

Record outside the repository (in the operator's private notes): the
decider's name (`<name>`, the host of `NUCLEUS_DECIDER_URL`), the front's
port (`<port>`), the public server and its SSH address and port, the
machine that runs the certificate job, and the path of its token file.

### First install

On the public server, as root, from a copy of this repository, with the
`nucleus-decider` release binary and a Caddy binary copied there (any
build: the front needs no DNS module; the script downloads nothing):

1. `tools/deploy/setup-decider.sh --print-config-template > /root/decider.toml`,
   then fill in the nodes' names and keys (`nucleus swarm pubkey` on each
   node) and check the timing values.
2. `tools/deploy/setup-decider.sh --config /root/decider.toml --binary <path>/nucleus-decider --caddy <path>/caddy --name <name> --port <port>`
   (the plan), then the same with `--apply`. It prints the decider's public
   key, the nodes' settings, the firewall command (or run it with
   `--apply-firewall`) and how to read this server's SSH host key.
3. `cat /etc/ssh/ssh_host_ed25519_key.pub` (copy it to the other machine).

On the machine with the token, as root, from a checkout:

4. `tools/deploy/setup-decider-cert.sh --name <name> --ssh-host <public server> [--ssh-port <ssh port>] --host-key <copied .pub> --caddy <caddy with the DNS module> --token-file <its environment file>`,
   then the same with `--apply`. It prints the delivery key's public half
   (`/var/lib/nucleus-decider-cert/ssh/id_ed25519.pub`).

Back on the public server:

5. The command of step 2 again with `--delivery-key <that .pub>` and
   `--apply`: the receiving user gets the key, forced to the receiver.

On the machine with the token:

6. `journalctl -u nucleus-decider-cert.service` until the certificate is
   obtained, then `systemctl start nucleus-decider-cert-push.service` and
   `cat /var/lib/nucleus-decider-cert/status.json` (result `delivered`).
   The front starts with the first installed certificate.

On every node:

7. Set `NUCLEUS_DECIDER_URL=https://<name>:<port>` and `[swarm]
   decider_key`, then `nucleus instance check`: the row "Swarm decider"
   says https, reachable and the certificate's days left.

A test decider beside the live one: the same steps with
`NUCLEUS_LAUNCHD_PREFIX=<test prefix>` in the environment (or the
checkout's `.env`), `--nucleus-bin <nucleus>` for the names, another port,
and `instance = "test"`; every name, folder and unit is the prefix's own.

### Renewal test

On the machine with the token: `tools/deploy/setup-decider-cert.sh
--force-renewal` (the plan), then with `--apply`: it stops the job's
Caddy, moves its certificates aside and starts it, so it obtains a new
certificate. Then `systemctl start nucleus-decider-cert-push.service`, check
`status.json` (a new `not_after_wall`) and the row of `nucleus instance
check` on a node. A renewal that fails for long is one needs-you line on
the node of that machine, 14 days before the delivered certificate ends
(Caddy renews 30 days before).

### Restore

The decider's state is `/var/lib/nucleus-decider` (its signing key, the
state file, the push store): keep a copy. On a rebuilt public server run
the first-install steps 2 and 5, stop the decider
(`systemctl stop nucleus-decider.service`), put the copy back (owner
`nucleus-decider`, folder 0700, files 0600), and start it. Without a copy:
a new key (every node's `decider_key` changes) and `nucleus-decider init
--term-floor <n>` as `tools/decider/README.md` says. The server's SSH host
key changes with a rebuild: run step 4 again with the new `--host-key`.
Then deliver the certificate again: `rm
/var/lib/nucleus-decider-cert/status.json && systemctl start
nucleus-decider-cert-push.service` on the machine with the token.

### Removal

On the public server `tools/deploy/setup-decider.sh --remove` (plan, then
`--apply`) stops and removes the units, the front, the receiver and the
program; it keeps the decider's settings, key and state and its account,
and prints how to remove them and the firewall rule. On the machine with
the token `tools/deploy/setup-decider-cert.sh --remove` removes the job,
its data and its account.
