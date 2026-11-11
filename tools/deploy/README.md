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
./tools/systemd/install.sh --no-start          # installed and enabled, not started yet
```

Gate before the move: `./tools/systemd/check.sh` passes for what runs
(Caddy, Tailscale, Syncthing, the signer, vault-sync), the heartbeat's
`homelab-services` watcher fires on a stopped unit and not after it is
back, and the restore test succeeded. The bots, ticks and dashboard must not
run on both machines at once: they start with the import.

## 2. The move

On the Mac:

```bash
./target/release/nucleus deploy move plan                         # what moves, what blocks it
./target/release/nucleus deploy move export --to <dir> --stop --dry-run
./target/release/nucleus deploy move export --to <dir> --stop
rsync -a <dir>/ <homelab>:<dir>/                                  # over the tailnet
```

On the homelab (stop what already runs there and writes `memory/`, e.g.
`systemctl --user stop nucleus-vault-sync.service`; `--start` starts every
control job):

```bash
./target/release/nucleus deploy move import --from <dir> --dry-run
./target/release/nucleus deploy move import --from <dir> --start [--set-aside-existing]
./tools/systemd/check.sh
```

Delete the bundle on both machines afterwards (it holds the WhatsApp login).
Rollback before the homelab started: `nucleus deploy move reopen --move-id
<id> --target-never-started` on the Mac. After it started: export on the
homelab, import on the Mac (with `--set-aside-existing` once the Mac was
retired, step 4).

## 3. The dashboard moves off the Mac

```bash
./tools/caddy/dns-point.sh --to <homelab>            # dry run: shows the current value
./tools/caddy/dns-point.sh --to <homelab> --apply    # prints the rollback
```

## 4. The Mac

```bash
# nucleus.toml = nucleus.toml.example with the tables of nucleus.mac.toml.example;
# .env: NUCLEUS_MACHINE_ROLE=node
./target/release/nucleus deploy move retire --move-id <id> --target-runs   # lifts the fence
./tools/deploy/install-node-binary.sh --apply
./tools/launchd/install.sh --dry-run
./tools/launchd/install.sh            # node jobs only; removes the bots, ticks, dashboard, Caddy
./tools/cloudflared/remove-route.sh   # then --apply if it finds the dashboard's rule
./tools/syncthing/setup.sh --tailnet-ip <mac> --peer-name homelab --peer-id <homelab id> --peer-ip <homelab> --apply
./tools/launchd/check.sh
```

The tailnet policy needs the daemon and Syncthing rules
(`docs/ADR-047-implementation-notes.md`, "Tailnet policy"). Gate: a task
placed on the Mac (`nucleus tasks start --requires app:Mail …` from the
homelab's terminal) runs there and its transcript is on the homelab.
