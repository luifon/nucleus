# Deploying the ADR-047 end state

The control plane (databases, bots, dashboard, ticks, work pipeline, chores)
runs on the homelab; the Mac is a node for Mac-only work and the operator's
sessions; placement and vault sync are on. ADR-047 §8 fixes the order:
**the homelab first, and tested; then the dashboard moves off the Mac; then
the Mac.** Every script below has a dry run; none runs by itself. Details
and the design are in `docs/ADR-047-implementation-notes.md` ("Final-state
deployment").

| File | What |
|---|---|
| `nucleus.homelab.toml.example`, `nucleus.mac.toml.example` | the tables of `nucleus.toml` that differ per machine |
| `setup-signer-user.sh` | the signer broker's own OS user and service (`--apply`) |
| `nucleus-signer.service.example`, `signer.plist.example` | its service (Linux, macOS) |
| `install-node-binary.sh` | the node daemon's root-owned binary and configuration (`--apply`) |

## 1. The homelab, tested

As the worker user (ADR-047 §6), in the checkout. The worker user has no
sudo: the lines marked `# as root` run in a root shell (the ssh session you
entered the worker user from). Entering the worker user with `su - <worker
user>` leaves out the user bus (`XDG_RUNTIME_DIR`,
`DBUS_SESSION_BUS_ADDRESS`); `tools/systemd/install.sh` and `check.sh` find
it in `/run/user/<uid>` themselves once linger is on, and stop with "no user
bus" when they cannot. For your own `systemctl --user` / `journalctl --user`
in that shell: `export XDG_RUNTIME_DIR=/run/user/$(id -u)`.

```bash
cargo build --release
# nucleus.toml = nucleus.toml.example with the tables of nucleus.homelab.toml.example;
# .env: NUCLEUS_MACHINE_ROLE=control, NUCLEUS_WORKSPACE_ROOT=<this checkout>,
#       NUCLEUS_BACKUP_REPOSITORY=<local path>, NUCLEUS_BACKUP_HDD_UUID,
#       NUCLEUS_SYNCTHING_API_KEY, NUCLEUS_TZ (the rest of .env: step 2)
loginctl enable-linger <worker user>           # as root

# as root (the worker user has no sudo): read the plan, then apply
<checkout>/tools/deploy/setup-signer-user.sh --workspace-user <worker user> --workspace-root <checkout>
<checkout>/tools/deploy/setup-signer-user.sh --workspace-user <worker user> --workspace-root <checkout> --apply
# then keygen + start, as printed (runuser … node keygen; systemctl enable --now nucleus-signer.service)

./tools/syncthing/setup.sh --tailnet-ip <homelab> --peer-name mac --peer-id <mac id> --peer-ip <mac> [--apply]

install -m 600 /dev/stdin ~/.config/nucleus/restic-password   # the repository password
./target/release/nucleus backup run && ./target/release/nucleus backup restore …   # a restore test

./tools/caddy/install.sh                       # renders tools/caddy/nucleus.caddy
./tools/caddy/install.sh --dry-run             # what it writes or replaces in /etc/caddy/conf.d
sudo ./tools/caddy/install.sh --apply          # install, validate, reload the system Caddy
curl -sI --resolve <host>:443:<homelab> https://<host>/

./tools/systemd/install.sh --dry-run
./tools/systemd/install.sh                     # control jobs in standby (see below)
```

The units point at the checkout the install script runs from
(`__WORKSPACE_ROOT__`), wherever it is; the script refuses when `.env`'s
`NUCLEUS_WORKSPACE_ROOT` names another folder.

With `NUCLEUS_MACHINE_ROLE=control` (or no role set, which installs every
job) and no import recorded here yet, the install script writes the
control-only units (bots, ticks, dashboard, chores) but does **not** enable
or start them: `nucleus deploy move live` says this machine does not hold
the control plane. A reboot, a restart of the user manager or an update
window's restart starts none of them, and `tools/systemd/check.sh` reports
them as WARN "standby" (on the live control plane a disabled control unit is
a FAIL, and so is a state the script cannot read). The jobs of both roles
(backup, vault sync, the update supervisor) run as usual. `deploy move
live --start` enables the control units (step 2). There is no flag that skips
the state: never run `deploy move init` here (step 2).

Every ADR-047 script reads the same state (`nucleus deploy move live`, via
`tools/deploy/control-state.sh`): `live`, `standby`, or unknown. The
install scripts never stop a control job: in standby they refuse when a
control job is enabled, running or loaded, and with an unknown state
(binary not built, a restore or move holding the gate) they change nothing.
`tools/restart-bots.sh` starts no control job on a standby machine and
skips a disabled one on the live machine.

The dashboard joins the homelab's existing system Caddy (`caddy.service`),
which already holds the tailnet address on `:80`/`:443`: there is no
Nucleus Caddy service on Linux. `install.sh` writes one site file,
`/etc/caddy/conf.d/nucleus.caddy` (root, 0644), bound to the tailnet
address with the DNS-01 certificate, validates the whole configuration and
reloads through Caddy's admin API; a failed validation or reload puts the
previous file back. Details in `tools/caddy/README.md`.

Gate before the move: `./tools/systemd/check.sh` passes for what runs
(Caddy, Tailscale, Syncthing, the signer, vault-sync), the heartbeat's
`homelab-services` watcher fires on a stopped unit and not after it is
back, and the restore test succeeded. The bots, ticks and dashboard must not
run on both machines at once: they start with the import.

## 2. The move

Only the live control plane exports, and an import never runs on a live
control plane (`deploy move live` says `live` there). The Mac has run the
control plane without a move, so it says so **once**, before its first
export, and never on another machine:

```bash
./target/release/nucleus deploy move init --dry-run                 # on the Mac: refused anywhere else
./target/release/nucleus deploy move init --first-control-plane     # writes memory/moved-in/genesis.json
./target/release/nucleus deploy move live                           # live: the first control plane
```

Before the export, on the Mac: no update window open (`nucleus generations
status`; accept or end it), and copy what the bundle does not carry (below).

On the Mac:

```bash
./target/release/nucleus deploy move plan                         # what moves, what blocks it
./target/release/nucleus deploy move export --to <dir> --target <homelab host> --stop --dry-run
./target/release/nucleus deploy move export --to <dir> --target <homelab host> --stop
rsync -a <dir>/ <homelab>:<dir>/                                  # over the tailnet
```

The dry run stops nothing, so it lists the control jobs that run now as
"stop the control plane's jobs first": expected; the export with `--stop`
stops them first. `--stop` stops **and disables** the control jobs and the
update window supervisor (they do not load again at the next login) and
ends the bots' tmux sessions. If the export then refuses because a stopped
bot left a row in flight (an outbound message `in_flight`, a turn
`running`, a claimed delivery): start the jobs again (nothing was fenced,
so no `reopen`: `tools/launchd/install.sh`, which enables them because the
Mac reads `live`), let the bot finish the row (`deploy move plan` until
nothing is listed), and run the export again.

On the homelab, stop what already runs there and writes `memory/` (a backup
already running is its service, not its timer); `live --start` starts them
again with the control jobs:

```bash
systemctl --user stop nucleus-vault-sync.service nucleus-backup.timer nucleus-backup.service \
  nucleus-generations-supervisor.timer
./target/release/nucleus deploy move import --from <dir> --dry-run   # move id, source, time, every refusal
```

The dry run must list no refusal: clear each one first (a test database of
the homelab's own needs `--set-aside-existing`). The move then takes three
commands, each typed in a terminal on its own machine (an `ssh -t` session
into the homelab is a terminal). Nothing secret travels between them: the
Mac signs which one machine goes live.

```bash
# 1. on the homelab: install in standby, print the receipt
./target/release/nucleus deploy move import --from <dir> --move-id <id> [--set-aside-existing]
# 2. on the Mac, in a terminal no Claude session runs in: sign the go-live code
<mac workspace>/target/release/nucleus deploy move --root <mac workspace> hand-over confirm --move-id <id> --receipt <receipt>
# 3. on the homelab: go live (enter the code; --start enables and starts the control jobs)
./target/release/nucleus deploy move live --move-id <id> --start
```

1. The import checks everything first (the move sequence, a live control
   plane here, an update window, the homelab's own state, open files, the
   move id). Any refusal stops it with nothing changed on either machine.
   Then it fences the homelab, installs the bundle **in standby** (nothing
   runs: every Nucleus command but `deploy move` refuses) and prints a
   receipt: `nucleus-move-receipt:<move id>:<machine id>:<manifest
   hash>:<state hash>`, and the two commands that follow. The machine id
   (`memory/machine-id`, made once, never moved) names this workspace on
   this host. Ctrl-C during the install: run the same import again; run in
   standby it prints the same receipt again.
2. `hand-over confirm` on the Mac takes the receipt (as `--receipt`, or
   pasted at its prompt), shows a code on the terminal that you type back,
   checks that the receipt names this move and the bundle the Mac exported
   and that no other machine was confirmed for this move, records `handed`
   for that machine, signs the go-live code and deletes the move's private
   key (`memory/moved-out/<id>/hand-over.key`, which never left the Mac). It
   prints the code. From then on the Mac refuses `reopen` for good. The same
   receipt prints the same code again (also after `retire`, step 4); any
   other receipt is refused.
3. `live --move-id <id>` on the homelab asks for the code (or takes
   `--code`), verifies it with the public key of the bundle it imported, for
   its own machine id and the state it holds now, and only then goes live: a
   new authorization epoch, the import record, the fence lifted. A code for
   another machine, another move, or a state changed in standby is refused.
4. As root, `<checkout>/tools/deploy/setup-signer-user.sh --workspace-user
   <worker user> --workspace-root <checkout> --apply` (the signer's read
   access to the new tasks.db), then, as the worker user,
   `./tools/systemd/check.sh`.

What this guarantees: no bundle, receipt, copy of a workspace's
`machine-id` or copied go-live code makes a second machine live. The code
names one machine and one installed state, and the Mac signs once per move,
after it recorded the hand-over. Importing the same bundle on a second
machine (a trial checkout, a rebuilt homelab, a VM) gives a second receipt,
which `hand-over confirm` refuses. A clone of the whole host with the same
path is the same machine to this check. `hand-over confirm` refuses a
detached process (no terminal) and a terminal on which a Claude process
runs, and reads its typed code from the terminal itself; the ADR-040 hook
refuses sessions' reads and writes of `memory/moved-out/`. Like every
ADR-033 check this is not a sandbox, but nothing a session could read there
makes a machine live except through the operator's confirm.

The import refuses a bundle that is not the newest move for this machine
(an older bundle, one already imported, one that does not follow the move
that fenced it), and without `--move-id` naming the bundle the dry run
showed; it checks the sequence again under the writers lock. It prints how
many saved approval rules no longer verify (their MAC is under the Mac's
approvals key): add them again on the homelab.

Delete the bundle on both machines once the homelab is live (step 3): it holds
the WhatsApp login, and until then it is the only copy a recovery may need.

**Rollback before the confirm** (step 2; a refused import never got there):
on the homelab, `nucleus deploy move discard --move-id <id> [--dry-run]` if
it imported in standby (it moves the installed files to
`memory/moved-aside/<time>-discarded-<id>/` and lifts the fence; the
homelab's own state set aside by the import stays in
`memory/moved-aside/<earlier time>/`). On the Mac, `nucleus deploy move
reopen --move-id <id> --target-checked <homelab host> --start` (this deletes
the move's private key, so no machine ever goes live with this bundle;
delete the bundle). `nucleus deploy move status` on the homelab must not
show the move live. **After the confirm** the Mac refuses `reopen` for
good, and the rollback is the reverse move: finish step 3 on the homelab,
then export there and import, confirm and go live on the Mac (with
`--set-aside-existing` once the Mac was retired, step 4). A reverse move
rolled back the same way before its own confirm (`reopen` on the homelab,
`discard` on the Mac) leaves the Mac fenced by its first export again:
`discard` puts back the fence the returning import replaced, so `retire`
of that export still works (the dry run says so). A target discarded by
mistake after the source confirmed its receipt is not lost: import the same
bundle there again; it prints the same receipt, and the go-live code still
fits (`discard` says this too). Keep the bundle until the target is live.

An export or import killed half-way (Ctrl-C during the copy) leaves the
gate of its move closed: `nucleus deploy move status` names it, and
`nucleus deploy move abort --txn <txn> --dry-run` shows what clearing it
does. It is refused for 2 minutes after the gate closed (the move may still
run) and for an import whose fence is still there (run that import or
`live` again, or `discard` it). For an export that fenced the machine it
removes only the gate; if the export stopped before the login left the
workspace, it moves the login aside first (`hand-over confirm` refuses
while a login is in the workspace of a fenced machine). For an export that
stopped before its fence it also deletes `memory/moved-out/<id>/` (its
records and private key; nothing left the machine). An export that reports "failed half-way and could not
be undone" needs `abort --txn move-out-<id>` first, then `reopen` (it names
both). A `hand-over confirm` or `reopen` killed while it records its
decision leaves no partial `decision.json` (it is published whole): run it
again. A confirm killed between its record and its signature: run it again
with the same receipt; `retire` refuses until a code was signed.

**Recovery with no command.** One case is left: a homelab lost for good
after the confirm (a dead disk before step 3, or after it). The Mac refuses
`reopen` and holds only the stale state it exported. If the homelab went
live and has a backup, restore it there: it is the control plane again. If
it was still in standby, a restore helps only on the same host and
workspace path (the machine id must match the receipt; `nucleus deploy
move status` on the homelab prints both, and the Mac prints the code again
from the receipt). Otherwise bring the Mac back by hand, in its own
terminal (the ADR-040 hook refuses sessions there), and only when the
homelab will never run again; a homelab that does come back afterwards must
be wiped, never started:

- **The Mac was not retired** (`status` shows the fence of the move):
  remove only `memory/moved-out/<id>/decision.json`, keep the fence, and
  run `nucleus deploy move reopen --move-id <id> --target-checked <homelab
  host> --start`. It brings the login back from
  `memory/moved-out/<id>/whatsapp-auth`, records the reopen and lifts the
  fence; `nucleus deploy move live` then reads live.
- **The Mac was retired** (`status` shows "retired"): `retire` deleted the
  Mac's login copy, so the login comes from the bundle
  (`<bundle>/data/messaging/whatsapp/auth`) or from a new WhatsApp pairing.
  Keep the bundle until the homelab runs `live` (step 3) for this reason.
  With the jobs stopped: move everything under
  `memory/moved-out/<id>/state/` back to the same paths in the workspace
  (`state/memory/x.db` to `memory/x.db`, with its `-wal`/`-shm`); copy the
  bundle's login to `messaging/whatsapp/auth`; add
  `"reopened_at": "<now, RFC 3339>"` to `memory/moved-out/<id>/move.json`;
  and remove `memory/control-plane-elsewhere.json` last. `nucleus deploy
  move live` then reads live. Set `NUCLEUS_MACHINE_ROLE=control` and run
  the install script to start the control jobs.

### Not in the bundle: copy or recreate before `live --start`

- **`.env`** (bot tokens, WhatsApp ids, Cloudflare token, ntfy, the
  e-mail accounts and the rest): the homelab's `.env` from step 1 holds only
  its own keys, and the control jobs read the whole file when `live --start`
  starts them. Copy the Mac's `.env` over the tailnet and keep the
  homelab's own values for the machine-specific keys, mode 600, owned by the
  worker user:

  ```bash
  # on the Mac
  scp <mac workspace>/.env root@<homelab>:/root/mac.env
  # on the homelab, as root
  cd <checkout>
  keys='NUCLEUS_MACHINE_ROLE|NUCLEUS_WORKSPACE_ROOT|NUCLEUS_TIER2_DIR|NUCLEUS_BACKUP_[A-Z_]+|NUCLEUS_SYNCTHING_API_KEY|NUCLEUS_LAUNCHD_PREFIX|NUCLEUS_CLAUDE_BIN|NUCLEUS_LOGINS_DASHBOARD_SOCKET|NUCLEUS_EXTRA_TAILNET_SERVICES|WHISPER_[A-Z_]+|WHATSAPP_DOCUMENTS_DIR'
  ( umask 077
    { grep -Ev "^(export )?($keys)=" /root/mac.env; grep -E "^(export )?($keys)=" .env; } > .env.new )
  install -o <worker user> -g <worker user> -m 600 .env.new .env && rm -f .env.new /root/mac.env
  grep -E "^(export )?($keys)=" .env               # check each against this machine
  ```

  Machine-specific (never the Mac's value): `NUCLEUS_MACHINE_ROLE`
  (`control`), `NUCLEUS_WORKSPACE_ROOT` (this checkout; the install scripts
  refuse another), `NUCLEUS_TIER2_DIR`, `NUCLEUS_BACKUP_REPOSITORY` and
  `NUCLEUS_BACKUP_HDD_UUID`, `NUCLEUS_SYNCTHING_API_KEY` (this machine's
  Syncthing), and the paths and per-host services when set:
  `NUCLEUS_CLAUDE_BIN`, `WHISPER_*`, `WHATSAPP_DOCUMENTS_DIR`,
  `NUCLEUS_LOGINS_DASHBOARD_SOCKET`, `NUCLEUS_EXTRA_TAILNET_SERVICES`
  (`NUCLEUS_LAUNCHD_PREFIX` is the Mac's only). Every other key, the
  `NUCLEUS_NTFY_*` three included, is the same on both machines. The bundle
  does not carry `.env` because every token in it would sit in plain text in
  a bundle folder that is copied across machines and left on both disks,
  and an import would overwrite the homelab's machine-specific keys: the
  fence covers state, not configuration.

- **Tier 2 memory** (`NUCLEUS_TIER2_DIR`, `~/.claude/projects/<cwd>/memory/`):
  every bot session loads it and the distiller writes it. Copy the folder
  to the homelab's `NUCLEUS_TIER2_DIR` (the path differs per machine).
- **`.nucleus/`** (operator skills, its own git repository): clone or
  copy it into the homelab's checkout, or skill-fire reminders that name a
  personal skill fail.
- **Browser logins** (`~/.nucleus/playwright-profile`,
  `playwright-storage.json`): log in again on the homelab
  (`tools/playwright-auth`, skill `browser-auth-recovery`).
- **Approval rules** (`memory/approvals.db` moves, but each rule's MAC is
  under the Mac's key): add them again (`nucleus approvals rules add`);
  the import prints how many no longer verify. Seal the homelab's settings
  with its own key. On the Mac, `retire` (step 4) moves the carried
  `approvals.db` into `memory/moved-out/<id>/state/` too, so the Mac's own
  sessions start with no saved rules (more asks, never fewer): add the ones
  they need there again.

## 3. The dashboard moves off the Mac

```bash
./tools/caddy/dns-point.sh --to <homelab>            # dry run: shows the current value
./tools/caddy/dns-point.sh --to <homelab> --apply    # prints the rollback
```

It accepts only an address of a device in this tailnet and refuses while
the hostname has an AAAA record (remove it first).

The dashboard stays tailnet-only (ADR-011): no cloudflared route is added
for it on either machine. The homelab's existing tunnel delivers its public
hostnames to the system Caddy on `127.0.0.1:8480`; that listener must never
get a dashboard site (the Caddy installer refuses while another `conf.d`
file names the dashboard's host). The record above is DNS-only and points
at the tailnet address, never at the tunnel.

## 4. The Mac

The control jobs must be gone from the Mac before its fence is lifted:
`retire` refuses while the role is not `node` or any control job's plist is
installed or loaded, and until `hand-over confirm` signed the go-live code.
It may run before the homelab went live (step 3): the code stays printable
from the receipt.

```bash
# nucleus.toml = nucleus.toml.example with the tables of nucleus.mac.toml.example;
# .env: NUCLEUS_MACHINE_ROLE=node, NUCLEUS_NTFY_URL / _TOPIC / _TOKEN (the node's alerts)
./tools/launchd/install.sh --dry-run
./tools/launchd/install.sh            # node jobs only; removes the bots, ticks, dashboard, Caddy
                                      # (the node jobs wait at the fence until the retire)
./target/release/nucleus deploy move retire --move-id <id> --dry-run
./target/release/nucleus deploy move retire --move-id <id> --target-runs   # lifts the fence
./tools/deploy/install-node-binary.sh --apply
./tools/cloudflared/remove-route.sh   # then --apply if it finds the dashboard's rule
./tools/syncthing/setup.sh --tailnet-ip <mac> --peer-name homelab --peer-id <homelab id> --peer-ip <homelab> --apply
./tools/launchd/check.sh
```

`retire` (only after the confirm signed, with no update window open) sets
the Mac's stale state aside in `memory/moved-out/<id>/state/` (with a login
state an interrupted export left in the workspace), deletes the stale copy
of the WhatsApp login and the move's private key if still there, and writes
`memory/control-plane-elsewhere.json`. From then on the Mac runs only the
node's jobs (`backup`, `generations`, `node`, `vault-sync`: generated from
the node role of `tools/jobs.toml` into `core/src/restore_gate_node_jobs.rs`,
so a node job added there runs here), the operator's node tools
(`vault-search`, `session-search`, `secrets`, `deploy`, `approvals`,
`delete-guard`), `deploy move` and the other always-exempt commands, and
opens only the node's databases (`approvals.db`, `vault_sync.db`,
`vault_index.db`, `backup_offsite.db`, `machine_state.db`,
`session_index.db`, `chore_state.db`). `machine_state.db` (the backup's and
vault sync's watermarks), `session_index.db` and `machine-id` belong to each
machine and never move. Every other command and every other database under
`memory/` (`reminders`, `tasks`, `skills suggest`, `usage`, the bots, the
dashboard, the chores; `reminders.db`, `tasks.db`, `skill_learner.db`,
`usage.db`, …) is refused with "the control plane runs on <homelab>; run it
there", and the WhatsApp scripts exit as at a closed gate. A session on the
Mac that sets a reminder, starts a task or files a skill suggestion
therefore fails loudly instead of writing a row nothing acts on. The
go-live of a later move back to the Mac removes the marker.

Two things change for what still runs on the Mac:

- **Alerts.** The node's jobs cannot reach the WhatsApp queue (it is on the
  homelab and refused here). On a retired machine every `whatsapp-dm` alert
  channel of the backup and of the update window supervisor is sent
  through ntfy instead, and `nucleus.mac.toml.example` sets
  `alert_channels = ["ntfy"]` in `[backup]` and `[generations]`. Set the
  three `NUCLEUS_NTFY_*` values in the Mac's `.env`; without them the alert
  is only logged (the backup run still fails with its own reason, and
  `alerts.log` in the generations folder keeps every window alert).
- **Engineer knowledge (ADR-042).** `engineers` is a control-plane command,
  refused on the Mac. The SessionStart hook says so in each session instead
  of printing nothing: run `nucleus engineers install-hook` again on the Mac
  to install the new script.

The tailnet policy needs the daemon and Syncthing rules
(`docs/ADR-047-implementation-notes.md`, "Tailnet policy"). Gate: a task
placed on the Mac (`nucleus tasks start --requires app:Mail …` from the
homelab's terminal) runs there and its transcript is on the homelab.
