# ADR-043 implementation notes — update generations, snapshots and rollback

Status: implemented on a branch, not installed on the live system. ADR-043 is
still a draft; these notes record the choices made while building it and what
is still open.

## What was built

| Part | Where |
|---|---|
| Install, window, rollback, self-test, CLI | `chores/generations/` (library `generations`) |
| Commands | `nucleus generations install\|supervise\|status\|keep\|rollback-now\|protocol`, `nucleus rollback`, `nucleus self-test`, `nucleus schema-versions`, `nucleus --version` (`nucleus/src/main.rs`) |
| Schema registry | `nucleus_core::migrate::Schema`; one `pub const SCHEMA` next to each database's migrations; the list in `nucleus/src/schemas.rs` |
| Authorization epoch | `core/src/authz_epoch.rs` (`memory/authorization-epoch.json`) |
| Confirmations closed on restore | `nucleus_core::work::store::invalidate_open_confirmations` |
| Settings | `[generations]` in `nucleus.toml` (`GenerationsConfig`, `load_generations`); documented in `nucleus.toml.example` |
| Build script | `tools/build.sh` hands the signed copy to `<copy> generations install` instead of `mv` |
| Supervisor job | `tools/launchd/generations-supervisor.plist.example`, `agents.toml` entry |

## How an install runs

1. `tools/build.sh` builds, signs a copy in `target/release/`, verifies it,
   and runs `<copy> generations install --binary <copy> --root <repo>
   --built-at <mtime> [--source-rev <rev>]`. The install code is the new
   build's code; a failure in it stops the install with the installed binary
   unchanged.
2. With `generations/generations.lock` held, the install identifies the
   installed generation by the SHA-256 of `target/release/nucleus`. A file
   that matches no generation is adopted as one (marked `adopted`).
3. The candidate must answer `--version` and `schema-versions` within 60
   seconds, or it is not installed.
4. The candidate is copied to `generations/gen-<N>/` with
   `generation.json` (version, build time, source revision, hash, migration
   versions per database, the generation it was installed over).
5. Each registered database that exists and whose `schema_migrations` ledger
   lacks a version of the candidate is copied with the online backup API and
   `quick_check` (`backup::sqlite::snapshot`, ADR-039) into
   `gen-<previous>/snapshots/for-<N>/`. All or nothing: a failed copy removes
   the partial directory and the new generation, and the install stops.
6. A copy of the generation is moved over `target/release/nucleus` by a
   rename, after the signature check (`codesign --verify --strict` and the
   authority, as `build.sh verify`).
7. The window is written, the rollback target's binary is copied to
   `generations/supervisor/nucleus`, and generations beyond 3 are removed.
8. After the lock is released: the launchd jobs that keep a process of the
   binary are restarted (`launchctl kickstart -k` of each
   `<prefix>.*.plist` whose program is `target/release/nucleus` and that has
   `KeepAlive`; interval jobs run the new file on their next run), and the
   supervisor is started from `generations/supervisor/nucleus` in its own
   session (`setsid`), logging to `generations/supervisor.log`.

`build.sh` then verifies the installed signature, cleans `target/release/` and
runs the job check, as before.

## Choices

**Generations directory (footnote 1).** `[generations] dir`, default
`<root>/generations/`, gitignored as `/generations/`. A `dir` inside
`target/` is refused at load. It is outside `memory/`, so the ADR-039 backup
does not copy binaries and snapshots.

**Which code runs where.** The install runs the candidate's code (it is the
only code that knows the candidate's migration list, and a failure there
leaves the installed binary unchanged). The supervisor runs only from
`generations/supervisor/nucleus`, the rollback target's copy, and runs the
candidate only as child processes with a deadline. The test
`nucleus/tests/generations_it.rs` checks the supervisor's command line and
the copy's hash.

**Supervisor protocol.** The install starts a supervisor only when the target
generation prints the protocol number (`nucleus generations protocol` → `1`).
The first install with this feature adopts the binary built before ADR-043,
which has no supervisor; that install opens no window and says so. Every
later install has a window. The supervisor is never started from the
candidate.

**Restart after a reboot.** The install starts the supervisor directly. The
launchd job `generations-supervisor` starts the same file every minute and at
login; a second supervisor exits at once (`supervisor.lock`, `flock`), and
with no open window the supervisor exits 0. Before the first window the job
exits 0 because the copy does not exist yet. A supervisor releases its lock
while it still holds `generations.lock` when it exits, so an install that
opens a window at that moment always finds the lock free.

**The checks (footnote 2).** Each round runs, against
`target/release/nucleus`, with `[generations] check_timeout` (default 2
minutes) per check:

- `nucleus --version`;
- `nucleus self-test --root <root>`: `[generations]` and the full settings
  load (`nucleus.toml`, `.env`); the schema registry is valid; no database
  ledger holds a version the build does not know; the migrations the build
  has not applied yet run on a private copy of each database (online backup
  API into a temporary directory; databases above `rehearse_max_bytes`,
  default 512 MiB, are only read). It writes nothing to the operator's
  databases and sends nothing;
- the heartbeat's service checks: `tools/launchd/check.sh --since <window
  start>` (configurable as `service_check`). ADR-026's heartbeat itself is a
  Claude session reading a vault checklist; `check.sh` is the code-owned
  check of the same launchd jobs (loaded, no LWCR flags, no code-signature
  crash report since the window started).

The first round runs one interval after the install (default 1 minute), so
restarted services have started. A last round runs at the end of the window,
and only that round decides.

**Alerts.** Alert-first: a build that never fails sends nothing. One alert
when a round fails after a passing round, one when it passes again, one at
the end (rolled back, or kept after a failure, or kept by the operator), one
when a rollback fails or the window is abandoned. Every alert is appended to
`generations/alerts.log`, then sent on `[generations] alert_channels`
(default `whatsapp-dm` through the outbound queue that the TypeScript bot
drains, so delivery does not depend on the Rust build under check; `ntfy`
optional). Each alert has a key, and the WhatsApp queue entry uses it as its
dedup key. Texts are code-owned English in `supervisor::texts`.

**Window length.** `check_window` (default `30m`), `check_interval`
(default `1m`), as `<n>s|m|h`. The supervisor reads `[generations]` on every
pass, so a changed `check_window` moves the end of an open window (counted
from its start).

**Fix inside the window (footnote 6).** An install while a window is open
closes that window as `superseded` and opens a new one whose rollback target
stays the known-good generation and whose chain lists every install since
it. A rollback at the end of the fix's window installs the known-good
generation and restores, for each database, the snapshot taken before the
first install of the chain that changed it (that copy has the schema the
known-good generation knows). Rotation never removes the target, the chain,
the installed or the known-good generation, so more than 3 generations can
exist while a chain is open.

**Operator answers (footnote 5).** `nucleus generations keep` and `nucleus
generations rollback-now` record the answer in `window.json` with the lock
held; the supervisor applies it within a second. The alert names the commands
with the supervisor copy's path, which works when the candidate cannot start.
When no supervisor holds its lock, the command starts one. During an open
window `nucleus rollback` records "roll back now". Reading "keep it" and
"roll back now" as plain words on WhatsApp is not built (see open items).

**Rollback order.** With `generations.lock` held:
1. plan the restores; check the target's hash and signature;
2. copy each live database to restore into
   `gen-<rolled back>/replaced-dbs/<time>/` and compare that copy with the
   snapshot (the lost-writes list);
3. if anything is restored, increment the authorization epoch before any
   database is written;
4. move the target binary into place by a rename;
5. restore each database with the backup API (the live database keeps its
   journal mode; `quick_check` before and after), then close every open
   confirmation in `work.db` as `invalidated`;
6. record the target as installed and known good, mark the rolled-back
   generations;
7. restart the services.

**Lost writes (footnote 4).** Per database and table: rows added, changed
(same rowid, different values in the columns both versions have) and removed
between the snapshot and the copy taken just before the restore. Tables added
by the migrations count all rows as added; FTS virtual tables and their shadow
tables are left out. The copies in `replaced-dbs/` keep the rows themselves.

**Authorization epoch (§4).** `memory/authorization-epoch.json` holds a
counter and its history. It is in no snapshot, so a restore cannot move it
back. `nucleus_core::authz_epoch::is_current(root, issued_in)` is the check
ADR-040 grants will use; a missing file is epoch 0, an unreadable one is an
error (fail closed). The flow test
`a_failing_build_with_a_migration_restores_…` stores a grant row in epoch 0,
consumes it after the snapshot, rolls back, and checks that the restored
unconsumed row is refused by the epoch.

**`nucleus rollback` (§5).** Installs the generation the installed one was
installed over. Without a schema change it restores the binary only. With a
schema change it prints the writes a restore would lose (comparison on
temporary copies) and refuses: "a rollback that restores snapshots needs the
operator's approval (ADR-043 §5), and approvals (ADR-040) are not built yet:
nothing was changed".

**Identical build.** A build with the same hash as the installed generation
installs nothing and opens no window; `build.sh` continues.

**WhatsApp bot (footnote 3).** `memory/whatsapp.db` is not in the registry
and never snapshotted or restored.

## Tests

- `chores/generations` unit tests (15): window timer, alert-once, end-of-window
  decision, operator answers, changed length; snapshot take, restore (WAL
  kept), diff; failed snapshot leaves nothing; changed-schema detection;
  registry path check; rename install with new inode; lock; resident-job
  selection; hung command killed at the deadline; self-test rehearsal on a
  copy only, failing migration, database ahead of the build.
- `chores/generations/tests/flow_it.rs` (10), temporary root, shell-script
  builds, no signing, no launchd, no messages: rotation of 4 builds with
  snapshots removed and `target/release/` holding only the binary; adoption,
  and no window with a pre-ADR-043 target; identical build; snapshot only for
  the changed database; a failed snapshot stops the install with the binary
  unchanged; failing build → one alert, rollback at the end, binary only,
  data kept; failing build with a migration plus writes → snapshot restored,
  lost writes listed, epoch 1, grant refused, unchanged database keeps its
  writes, live copy kept; fix inside the window cancels the rollback; keep
  it; roll back now; changed window length; `nucleus rollback` binary only
  and refused with a schema change.
- `nucleus/tests/generations_it.rs` (2): the real binary as the previous
  generation, a candidate that exits at once and one that hangs; the install
  runs as a subprocess and starts the real detached supervisor; both are
  rolled back at the end of the window; the supervisor's command line is the
  previous generation's copy; the supervisor exits after the window.
- `nucleus/src/schemas.rs`: every `pub const SCHEMA` in the workspace is in
  the registry.
- `core`: authorization epoch; `[generations]` defaults and invalid values;
  an invalidated confirmation does nothing (pipeline test).
- `tools/tests/test-build.sh`: the install goes through `generations install`
  with absolute paths; a refused install leaves the binary unchanged and runs
  no cleanup and no job check.

## Open items

- **ADR-040 approvals.** `nucleus rollback` with snapshots refuses until the
  approval store exists. The epoch is ready for it; grants must record the
  epoch they were issued in.
- **Reconciliation after a restore (§4).** Queued work in a restored database
  is not yet checked against actions completed outside Nucleus between the
  snapshot and the restore. Existing protections: work items block on an
  unknown remote ref before a push (ADR-036); `whatsapp.db` (the outbound
  queue) is never restored. `tasks.db` rows restored as running or queued are
  not reconciled.
- **Plain-language answers on WhatsApp.** The alert asks for "keep it" / "roll
  back now"; the DM chat session can run the commands, but there is no
  code-owned interpreter path as ADR-036 has for work decisions.
- **Partial restore.** If one database restore fails after the binary moved,
  the window is marked abandoned and an alert is sent; the other databases may
  already be restored. No automatic retry.
- **Writes between restore and restart.** Resident daemons of the candidate
  keep running until step 7 and can write to a restored database in that
  interval.
- **A database the candidate created** is left in place by a rollback.
- **Self-test cost.** While a database has migrations the services have not
  applied yet, every round rehearses them on a fresh copy; the copy stops when
  the services have migrated the database.
- **Install of the plist.** `generations-supervisor` takes effect after
  `tools/launchd/install.sh`; its paths assume the default `[generations]
  dir` and the checkout at `__USER_HOME__/Development/nucleus`, like the other
  templates.
- **Verification on the live system** (not run, by instruction): codesign
  verification and a new inode on the real `target/release/nucleus` after an
  install and a rollback, and a vault read from a launchd job afterwards
  (Full Disk Access still applies).
- **ADR text.** ADR-043's status and ADR-030's "Install" paragraph still
  describe the plain `mv`; update both when the ADR is accepted.
