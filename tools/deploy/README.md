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

On macOS, the signer installer boots out the loaded LaunchDaemon, waits
for it to unload, and bootstraps the installed plist. It checks that the
same running PID survives consecutive checks. On a first install, create
the signing key and set the printed `[nodes]` values before applying a
second time to start the service. Launchd starts the root-owned binary
with the account names sealed in the plist. The bootstrap gives the signer
an anonymous socket to its caller inspector and drops privileges before
either process reads workspace settings. The signer keeps its separate OS
account and signing key. The inspector runs as the workspace user because
macOS restricts process arguments and controlling-terminal data across
users.

On macOS, build with `tools/build.sh` to sign with hardened runtime.
The bootstrap requires that flag and rejects `get-task-allow`. The
signer and node installers use Python 3 to copy owner-checked workspace
settings from no-follow descriptors. The signer installer uses the same
checks before updating workspace ACLs or modes. Linux also needs
`setfacl` and a kernel with `SO_PEERPIDFD` for forwarding.

Run `./tools/launchd/install.sh node` as the workspace user after a node
binary refresh. The user agent is booted out and bootstrapped against the
new binary. Replacing an executable can invalidate launchd's cached code
identity until the job is unloaded.

### Verify the installed macOS signer

Use a dedicated test instance. Stage the generation and deploy archive
first, then run the committed `tools/deploy/refresh-macos-test-node.sh`
from an operator-verified root-owned copy. Compare its SHA-256 with
`git show <commit>:tools/deploy/refresh-macos-test-node.sh` before
execution and supply the independently checked binary and archive hashes.

1. Find the signer PID in `launchctl print system/<prefix>.signer` and
   its inspector child with `pgrep -P <signer-pid> -f node-signer-inspect`.
   Check both with `ps -o pid,ppid,uid,ruid,svuid,gid,rgid,svgid,command -p <signer-pid> -p <inspector-pid>`.
   The signer owns the signer credentials and the inspector owns the
   workspace credentials. Neither should retain root credentials.
   Use `KERN_PROC_PID`'s `kp_eproc.e_ucred` group list to verify that
   neither process retains supplementary groups. The inspector's parent
   is the signer. With `lsof -p <pid>`,
   check the inspector has only the private socket and its duplicate,
   standard output and error on `/dev/null`, and any ordinary runtime
   descriptors. Neither process needs an inherited workspace-file
   descriptor. Only the signer retains the service log descriptors.
2. Inspect the daemon executable with `codesign -d --verbose=4` and
   `codesign -d --entitlements :-`. Confirm the runtime bit and absence
   of `get-task-allow`. A debugger attach to the inspector from the
   workspace account should fail. Check that the installed generation
   still satisfies the previous designated requirement and that
   FDA-dependent jobs run from the generation path.
3. On the test instance, suspend the inspector with
   `kill -STOP <inspector-pid>` from the workspace account. A forward
   must time out without a signature. Resume it with
   `kill -CONT <inspector-pid>` and verify the next benign forward.
   Terminate the test inspector and check that the signer logs its loss,
   exits 76, and launchd replaces both PIDs. A second loss within five
   minutes should yield one signer-inspector notice through the existing
   swarm notice queue. Additional losses keep the same episode until
   an hour passes without another loss.
4. With the test node a worker, check a benign ledger forward from a
   terminal, an operator-started Claude session, and a detached
   launchd job. The corresponding roles are operator, operator in a
   session, and detached. Bot chat and task-worker forwards should be
   refused. A turn reacting to an agent message cannot state a lower
   hop. A permitted ledger forward preserves that hop and the primary
   still refuses a task start from the reacting turn.
5. Record the ADR-033 same-UID limit in the test results. The signer
   does not establish physical operator presence, including for
   reminder conditions and fallback commands.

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
installation" and "After the review of the decider's installation". Both
scripts print their plan by default; `--apply` runs it as root, and can be
run again after a failure at any step.

Record outside the repository (in the operator's private notes): the
decider's name (`<name>`, the host of `NUCLEUS_DECIDER_URL`), the front's
port (`<port>`), the public server and its SSH address and port, the
machine that runs the certificate job, and the path of its token file.

**Work from a root-owned copy.** Root runs these scripts, their helpers
and the binaries they are given, so each script refuses to run as root
unless all of them, and every folder above them, are owned by root and not
writable by group or others. Never run them from the workspace user's
checkout (on the token machine that user runs the bots' and pipeline's
sessions). On each machine, as root:

    git clone <the repository URL> /root/nucleus-deploy
    cd /root/nucleus-deploy && git checkout <the reviewed commit> && git log -1

and copy the binaries there root-owned, for example
`install -o root -g root -m 0755 <built nucleus-decider> /root/nucleus-deploy/bin/nucleus-decider`.
Check a Caddy binary against its published checksum and give that hash
with `--caddy-sha256 <hex>`: the scripts check it on every run.

### First install

On the public server, as root, in `/root/nucleus-deploy`, with the
`nucleus-decider` release binary and a Caddy binary there (any build: the
front needs no DNS module; the script downloads nothing):

1. `tools/deploy/setup-decider.sh --print-config-template > /root/decider.toml`,
   then fill in the nodes' names and keys (`nucleus swarm pubkey` on each
   node) and check the timing values.
2. `tools/deploy/setup-decider.sh --config /root/decider.toml --binary <path>/nucleus-decider --caddy <path>/caddy [--caddy-sha256 <hex>] --name <name> --port <port>`
   (the plan), then the same with `--apply`. It prints the decider's public
   key, the nodes' settings, the one firewall rule (or adds it with
   `--apply-firewall`: ufw or firewalld, never a reload) and how to read
   this server's SSH host key.
3. `cat /etc/ssh/ssh_host_ed25519_key.pub` (copy it to the other machine).

On the machine with the token, as root, in its own `/root/nucleus-deploy`:

4. `tools/deploy/setup-decider-cert.sh --name <name> --front-port <port> --ssh-host <public server> [--ssh-port <ssh port>] --host-key <copied .pub> --caddy <caddy with the DNS module> [--caddy-sha256 <hex>] --token-file <its environment file>`,
   then the same with `--apply`. Caddy 2.8 or later. It copies the one
   token value into `/etc/nucleus-decider-cert/dns-token` (root, 0600) and
   prints the delivery key's public half
   (`/var/lib/nucleus-decider-cert/push/id_ed25519.pub`).

Back on the public server:

5. The command of step 2 again with `--delivery-key <that .pub>` and
   `--apply`: the receiving user gets the key, forced to the receiver.

On the machine with the token:

6. `journalctl -u nucleus-decider-cert.service` until the certificate is
   obtained, then `systemctl start nucleus-decider-cert-push.service` and
   `cat /var/lib/nucleus-decider-cert/status/status.json` (result
   `delivered`). The front starts with the first installed certificate.

On every node:

7. Set `NUCLEUS_DECIDER_URL=https://<name>:<port>` and `[swarm]
   decider_key`, then `nucleus instance check`: the row "Swarm decider"
   says https, reachable and the certificate's days left. After changing
   `NUCLEUS_DECIDER_URL` in the node's `.env`, run
   `tools/deploy/install-node-binary.sh --apply` and
   `tools/deploy/setup-signer-user.sh --apply` with the usual instance
   arguments before starting the node job. Both installers refresh
   root-owned settings that include the URL. The node refuses to start
   if the sealed settings still contain the previous URL.

A test decider beside the live one: the same steps with
`NUCLEUS_LAUNCHD_PREFIX=<test prefix>` in the environment (or the
checkout's `.env`), `--nucleus-bin <root-owned nucleus>` for the names,
another port and another `listen` port (the live ones are refused), and
`instance = "test"`; every name, folder and unit is the prefix's own.
On a host with only the deploy scripts, create a `nucleus.toml` alongside
them with `[instance]` and `test = true` on separate lines. Put
`NUCLEUS_LAUNCHD_PREFIX=<test prefix>` in the `.env` in the same
directory. Pass that directory as `--workspace-root` so the installer
reads these two files, and pass `--nucleus-bin` as above. Apply this
configuration on both hosts when the decider front and certificate issuer
are separate.

### Verification after an install

Run these once after the first install (and after a rebuild of either
machine). Placeholders: `<name>`, `<port>`, `<ssh port>`; the account names
are the live instance's.

1. **The result reaches the receiver.** On the public server after the
   first delivery:
   `stat -c '%U:%G %a' /var/lib/nucleus-decider-certin/result/result`
   shows `root:nucleus-decider-certin 640`; on the token machine
   `cat /var/lib/nucleus-decider-cert/status/status.json` shows
   `"result":"delivered"` and a non-zero `not_after_wall`.
2. **The token is in no environment.** On the token machine:
   `for p in $(pgrep -u nucleus-decider-cert) $(pgrep -u nucleus-decider-certpush); do tr '\0' '\n' < /proc/$p/environ | cut -d= -f1; done | sort -u`
   lists variable names only and none of the token file's;
   `stat -c '%U:%G %a' /etc/nucleus-decider-cert/dns-token` shows
   `root:root 600`; `systemctl show -p LoadCredential nucleus-decider-cert.service`
   names it.
3. **Root-owned inputs.** `stat -c '%U %a %n' /root/nucleus-deploy /root/nucleus-deploy/tools/deploy/*.sh <the binaries given> <the token file>`
   shows `root` and no group or other write; `namei -l <each path>` shows the
   same for every folder above.
4. **Listeners.** `ss -ltnp` before and after on the public server: the main
   web server still owns 80 and 443 with an unchanged PID
   (`ps -o pid,lstart -p <its pid>`); the front listens only on `<port>`, the
   decider only on loopback; on the token machine
   `ss -ltnp | grep -i caddy` shows nothing for the certificate Caddy.
5. `sysctl net.ipv4.ip_unprivileged_port_start` is 1024 or higher.
6. **Loopback services.** `ss -ltnp | grep -E '127\.0\.0\.1|\[::1\]'` on both
   machines: a loopback service the new accounts could reach (for example
   another web server's admin API on `localhost:2019`) is moved to a Unix
   socket.
7. **sshd.** `sshd -T -C user=nucleus-decider-certin,host=x,addr=203.0.113.1 | grep -Ei 'forcecommand|permittty|allowtcpforwarding|allowusers|allowgroups'`
   shows nothing that overrides the forced command; from the token machine
   `setpriv --reuid=nucleus-decider-certpush --regid=nucleus-decider-certpush --clear-groups -- ssh -F /dev/null -i /var/lib/nucleus-decider-cert/push/id_ed25519 -o UserKnownHostsFile=/etc/nucleus-decider-cert/known_hosts -p <ssh port> nucleus-decider-certin@<public server> id </dev/null`
   answers `refused …` (no shell), and the same with `-N -L 1:127.0.0.1:7390`
   is refused. When the token machine's address is stable, add
   `from="<its address>"` before `restrict` in
   `/var/lib/nucleus-decider-certin/.ssh/authorized_keys`.
8. **Rapid deliveries.** Six times within 10 s
   `systemctl start nucleus-decider-cert-push.service` on the token machine
   (the later ones report `wait`), then on the public server
   `systemctl is-active nucleus-decider-certin.path` says `active`.
9. **Reload.** After `tools/deploy/setup-decider-cert.sh --force-renewal --apply`
   and a push:
   `openssl s_client -connect <name>:<port> -servername <name> </dev/null 2>/dev/null | openssl x509 -noout -serial -enddate`
   shows the new serial; `journalctl --user -u nucleus-swarm-report --since -10min`
   on a node shows no failed report and no change of role.
10. **Firewall.** `ufw status numbered`, `firewall-cmd --list-all`,
    `nft list ruleset | head` and the cloud provider's security group: find
    which one is in front and that only TCP `<port>` was added.
11. `systemd-analyze security nucleus-decider.service nucleus-decider-tls.service nucleus-decider-certin.service`
    on the public server and
    `systemd-analyze security nucleus-decider-cert.service nucleus-decider-cert-push.service`
    on the token machine.
12. **DNS-01.** `journalctl -u nucleus-decider-cert.service | grep -i 'certificate obtained'`
    shows the certificate and `journalctl -u nucleus-decider-cert.service | grep -c "$(cat /etc/nucleus-decider-cert/dns-token)"`
    prints `0`; `dig +short TXT _acme-challenge.<name>` is empty again after
    the issuance; `nc -vz 1.1.1.1 53` works from that network.
13. **Root folders.** `stat -c '%U:%G %a %n' /var/lib/nucleus-decider-cert /var/lib/nucleus-decider-cert/*`
    shows the state folder `root:root 755`, `caddy` the issuer's 700, `push`
    the pusher's 700, `out` `root:nucleus-decider-certpush 750`, `status` the
    pusher's 755.
14. **Old install leftovers.** `ls -l /usr/local/bin/nucleus-decider` (remove
    it), and `systemctl cat nucleus-decider.service` shows the new unit.
15. **Timers.** `systemctl list-timers 'nucleus-decider-*'` shows the push
    timer (hourly) on the token machine and the installer timer on the
    public server; reboot the token machine once and check that
    `status.json` is fresh within the hour.
16. **Test instance.** If one is installed beside the live one,
    `ss -ltn | grep -E ':(<its port>|<its listen port>) '` before the install
    shows nothing, and its ports differ from the live instance's.

### Renewal test

On the machine with the token: `tools/deploy/setup-decider-cert.sh
--force-renewal` (the plan), then with `--apply`: it stops the job's
Caddy, moves its certificates aside and starts it, so it obtains a new
certificate. Then `systemctl start nucleus-decider-cert-push.service`, check
`status.json` (a new `not_after_wall`) and the row of `nucleus instance
check` on a node. A certificate that the decider's front serves with 14
days or less left is one needs-you line on every node (each reads the
certificate its own connections are served), whatever the certificate
machine reports.

### Restore

The decider's state is `/var/lib/nucleus-decider` (its signing key, the
state file, the push store): keep a copy. On a rebuilt public server run
the first-install steps 2 and 5, stop the decider
(`systemctl stop nucleus-decider.service`), put the copy back (owner
`nucleus-decider`, folder 0700, files 0600), and start it. Without a copy:
a new key (every node's `decider_key` changes) and `nucleus-decider init
--term-floor <n>` as `tools/decider/README.md` says. The server's SSH host
key changes with a rebuild: run step 4 again with the new `--host-key`.
The push compares what the front serves with its certificate every hour
and delivers again on its own; to do it at once, `systemctl start
nucleus-decider-cert-push.service` on the machine with the token.

### Removal

On the public server `tools/deploy/setup-decider.sh --remove` (plan, then
`--apply`) stops and removes the units, the front, the receiver and the
program; it keeps the decider's settings, key and state and its account,
and prints how to remove them, the firewall rule, an `AllowUsers` entry
and an earlier installer's binary. A removal while a delivery runs reports
the account still in use: run it again. On the machine with the token
`tools/deploy/setup-decider-cert.sh --remove` removes the job, its data and
both its accounts.
