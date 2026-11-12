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

As the worker user (ADR-047 §6), in the checkout:

```bash
cargo build --release
# nucleus.toml = nucleus.toml.example with the tables of nucleus.homelab.toml.example;
# .env: NUCLEUS_MACHINE_ROLE=control, NUCLEUS_BACKUP_REPOSITORY=<local path>,
#       NUCLEUS_BACKUP_HDD_UUID, NUCLEUS_SYNCTHING_API_KEY, NUCLEUS_TZ
sudo loginctl enable-linger "$USER"

./tools/deploy/setup-signer-user.sh            # read the plan
./tools/deploy/setup-signer-user.sh --apply    # then keygen + start, as printed

./tools/syncthing/setup.sh --tailnet-ip <homelab> --peer-name mac --peer-id <mac id> --peer-ip <mac> [--apply]

install -m 600 /dev/stdin ~/.config/nucleus/restic-password   # the repository password
./target/release/nucleus backup run && ./target/release/nucleus backup restore …   # a restore test

./tools/caddy/install.sh && ./tools/caddy/install.sh --apply
curl -sI --resolve <host>:443:<homelab> https://<host>/

./tools/systemd/install.sh --dry-run
./tools/systemd/install.sh                     # control jobs in standby (see below)
```

With `NUCLEUS_MACHINE_ROLE=control` and no import recorded here yet, the
install script writes the control-only units (bots, ticks, dashboard,
chores) but does **not** enable or start them: `nucleus deploy move live`
says this machine does not hold the control plane. A reboot, a restart of
the user manager or an update window's restart starts none of them, and
`tools/systemd/check.sh` reports them as WARN "standby" (on the live
control plane a disabled control unit is a FAIL, and so is a state the
script cannot read). The jobs of both
roles (backup, vault sync, the update supervisor) run as usual. The import's
`--start` enables the control units (step 2). Never pass
`--first-control-plane` here: it is for a control plane that never moved.

Every ADR-047 script reads the same state (`nucleus deploy move live`, via
`tools/deploy/control-state.sh`): `live`, `standby`, or unknown. The
install scripts never stop a control job: in standby they refuse when a
control job is enabled, running or loaded, and with an unknown state
(binary not built, a restore or move holding the gate) they change nothing.
`tools/restart-bots.sh` starts no control job on a standby machine and
skips a disabled one on the live machine.

Gate before the move: `./tools/systemd/check.sh` passes for what runs
(Caddy, Tailscale, Syncthing, the signer, vault-sync), the heartbeat's
`homelab-services` watcher fires on a stopped unit and not after it is
back, and the restore test succeeded. The bots, ticks and dashboard must not
run on both machines at once: they start with the import.

## 2. The move

Before it, on the Mac: no update window open (`nucleus generations status`;
accept or end it), and copy what the bundle does not carry (below).

On the Mac:

```bash
./target/release/nucleus deploy move plan                         # what moves, what blocks it
./target/release/nucleus deploy move export --to <dir> --target <homelab host> --stop --dry-run
./target/release/nucleus deploy move export --to <dir> --target <homelab host> --stop
rsync -a <dir>/ <homelab>:<dir>/                                  # over the tailnet
```

`--stop` stops **and disables** the control jobs and the update window
supervisor (they do not load again at the next login) and ends the bots'
tmux sessions. If the export then refuses because a stopped bot left a row
in flight (an outbound message `in_flight`, a turn `running`, a claimed
delivery): start the jobs again (nothing was fenced, so no `reopen`:
`tools/launchd/install.sh`, with `--first-control-plane` if the Mac's role
is set to `control`), let the bot finish the row (`deploy move plan`
until nothing is listed), and run the export again.

On the homelab (stop what already runs there and writes `memory/`:
`systemctl --user stop nucleus-vault-sync.service nucleus-backup.timer
nucleus-generations-supervisor.timer`; `--start` enables and starts every
control job, and those again):

```bash
./target/release/nucleus deploy move import --from <dir> --dry-run   # prints the move id, source, time
# the hand-over: the Mac gives the token over ssh, the import reads it on stdin
ssh <mac> '<mac workspace>/target/release/nucleus deploy move hand-over --root <mac workspace> --move-id <id>' \
  | ./target/release/nucleus deploy move import --from <dir> --move-id <id> --hand-over-stdin --start [--set-aside-existing]
./tools/deploy/setup-signer-user.sh --apply     # the signer's read access to the new tasks.db
./tools/systemd/check.sh
```

(The export and the import's dry run print this command with the paths
filled in.) The bundle alone cannot be imported: its manifest carries only
the hash of a token that stays on the Mac. `hand-over` records on the Mac,
once, that the move was handed over and prints the token into the pipe (it
refuses to print to a terminal). It is refused after a `reopen`, and after
it the Mac refuses a plain `reopen`. So a bundle whose export was reopened
can never be imported, also not from shell history; an unreachable Mac
makes the import refuse.

The import refuses a bundle that is not the newest move for this machine
(an older bundle, one already imported, one that does not follow the move
that fenced it), and without `--move-id` naming the bundle the dry run
showed; it checks the sequence again under the writers lock. It prints how
many saved approval rules no longer verify (their MAC is under the Mac's
approvals key): add them again on the homelab.

Delete the bundle on both machines afterwards (it holds the WhatsApp login).
Rollback before the hand-over: on the homelab `nucleus deploy move status`
must show no import of the move, then on the Mac `nucleus deploy move
reopen --move-id <id> --target-checked <homelab host> --start` (this
destroys the token; delete the bundle). After the hand-over the rollback is
the reverse move: export on the homelab, import on the Mac (with
`--set-aside-existing` once the Mac was retired, step 4). Only if the
homelab's import never started (its `deploy move status` shows no import
and no import runs): `reopen … --after-hand-over`.

An export or import killed half-way (Ctrl-C during the copy) leaves the
gate of its move closed: `nucleus deploy move status` names it, and
`nucleus deploy move abort --txn <txn> --dry-run` shows what clearing it
does (refused while the move may still run, and for an import whose fence
is still there: run that import again).

### Not in the bundle: copy or recreate before `import --start`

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
  with its own key.

## 3. The dashboard moves off the Mac

```bash
./tools/caddy/dns-point.sh --to <homelab>            # dry run: shows the current value
./tools/caddy/dns-point.sh --to <homelab> --apply    # prints the rollback
```

It accepts only an address of a device in this tailnet and refuses while
the hostname has an AAAA record (remove it first).

## 4. The Mac

The control jobs must be gone from the Mac before its fence is lifted:
`retire` refuses while the role is not `node` or any control job's plist is
installed or loaded.

```bash
# nucleus.toml = nucleus.toml.example with the tables of nucleus.mac.toml.example;
# .env: NUCLEUS_MACHINE_ROLE=node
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

`retire` (only after the hand-over, with no update window open) sets the
Mac's stale state aside in `memory/moved-out/<id>/state/`, deletes the
stale copy of the WhatsApp login and the hand-over token, and writes
`memory/control-plane-elsewhere.json`: from then on the control-plane
commands (`reminders`, `tasks`, `work`, `events`, `session-send`, the bots,
the dashboard, the chores) and the control databases (`reminders.db`,
`tasks.db`, `whatsapp.db`, `work.db`) are refused on the Mac with "the
control plane runs on <homelab>; run it there", and the WhatsApp scripts
exit as at a closed gate. A session on the Mac that sets a reminder or
starts a task therefore fails loudly instead of writing a row nothing
acts on. The import of a later move back to the Mac removes the marker.

The tailnet policy needs the daemon and Syncthing rules
(`docs/ADR-047-implementation-notes.md`, "Tailnet policy"). Gate: a task
placed on the Mac (`nucleus tasks start --requires app:Mail …` from the
homelab's terminal) runs there and its transcript is on the homelab.
