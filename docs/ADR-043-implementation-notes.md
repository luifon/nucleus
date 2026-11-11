# ADR-043 implementation notes — update generations, snapshots and rollback

Status: implemented on a branch, not installed on the live system. ADR-043 is
still a draft; these notes record the choices made while building it, the
changes made after the adversarial review of the first version, and what is
still open.

## What was built

| Part | Where |
|---|---|
| Install, window, rollback, self-test, CLI | `chores/generations/` (library `generations`) |
| Journal of the install or rollback in progress | `chores/generations/src/txn.rs` (`<dir>/txn.json`) |
| Reconciliation of queued work after a restore | `chores/generations/src/reconcile.rs` |
| Commands | `nucleus generations install\|supervise\|status\|keep\|rollback-now\|protocol`, `nucleus rollback`, `nucleus self-test`, `nucleus schema-versions`, `nucleus --version` (`nucleus/src/main.rs`) |
| Schema registry | `nucleus_core::migrate::Schema`; one `pub const SCHEMA` next to each database's migrations; the list in `nucleus/src/schemas.rs` |
| Authorization epoch | `core/src/authz_epoch.rs` (`memory/authorization-epoch.json`) |
| Restore gate | `core/src/restore_gate.rs` (`memory/restore-in-progress.json`), checked in `nucleus/src/main.rs` |
| Confirmations bound to an epoch | `work.db` migration 13 (`confirmations.epoch`); `open_confirmation` and `claim_confirmation` take the current epoch |
| Settings | `[generations]` in `nucleus.toml` (`GenerationsConfig`, `load_generations`, `physical_path`); documented in `nucleus.toml.example` |
| Build script | `tools/build.sh` hands the signed copy to `<copy> generations install` instead of `mv` |
| Supervisor job | `tools/launchd/generations-supervisor.plist.example` (reads `memory/generations-location`), `agents.toml` entry |

## How an install runs

1. `tools/build.sh` builds, signs a copy in `target/release/`, verifies it,
   and runs `<copy> generations install --binary <copy> --root <repo>
   --built-at <mtime> [--source-rev <rev>]`.
2. With `generations/generations.lock` held, the install first completes a
   transaction that a crash left in `txn.json` (see "Journal"). If that
   fails, nothing is installed.
3. It checks the directory: `owner.json` must name this root, and when
   `memory/generations-location` names another directory that has an open
   window or a journal, the install is refused (the `dir` setting changed
   during a window). It then records the directory in
   `memory/generations-location` and the validated settings in
   `settings.json`.
4. It identifies the installed generation by the SHA-256 of
   `target/release/nucleus`; a file that matches no generation is adopted.
5. The candidate must answer `--version` and `schema-versions` within 60
   seconds, or it is not installed.
6. Limits: an install inside an open window that would chain more than
   `chain_max_generations` installs (default 4) is refused. The free space
   must hold the generation's copy, the temporary file of the rename, the
   snapshots, a later rollback's copies of every database the chain would
   restore, plus 64 MiB kept free (`store::SPACE_MARGIN`).
7. The candidate is copied to `generations/gen-<N>/` with `generation.json`
   (version, build time, source revision, hash, migration versions per
   database, the generation it was installed over, and `absent_before`: the
   registered databases that do not exist yet).
8. Each existing registered database whose ledger lacks a version of the
   candidate is copied with the online backup API and `quick_check` into
   `gen-<previous>/snapshots/for-<N>/`. All or nothing.
9. The rollback target's binary is copied to `generations/supervisor/nucleus`
   (when the target speaks supervisor protocol 2).
10. The journal is written and synced. Only then: a verified copy of
    generation N is moved over `target/release/nucleus` by one rename; then
    `state.json`, the superseded window, the new window (with the validated
    settings), the rotation; then the journal is removed.
11. After the lock is released: the resident launchd jobs are restarted and
    the supervisor is started from `generations/supervisor/nucleus` with
    `--root` and `--dir`.

A failure before the rename (steps 2–10 up to the rename, including a failed
signature check of the copy) removes the generation and its snapshots and
leaves `target/release/nucleus` unchanged. A failure after the rename leaves
the journal; the install starts the supervisor, says the install did not
finish, and the supervisor completes the remaining steps.

## Journal (`txn.json`)

An install or a rollback changes the fixed binary path, the databases,
`state.json`, `window.json` and the authorization epoch; no single rename
covers them. Each transaction writes its step list before the first change;
each completed step is recorded; every step can be repeated; the journal is
removed last. `txn::recover` completes a journal and runs:

- first in every supervisor pass, before the supervisor compares the
  installed hash with the candidate, so a rollback interrupted after its
  binary rename is completed and never taken for an outside replacement;
- at the start of every install and every `nucleus rollback`.

An install journal whose rename has not happened is completed by doing the
rename; if the generation's file is gone, fails its check, or the installed
file is neither the previous generation nor the candidate, the install is
undone (`InstallAbandoned`, one alert). The supervisor that recovers runs
`supervisor/nucleus`, which the install or rollback set to the target's
binary before writing the journal. The journal carries the settings the
transaction started with; recovery uses them. A recovery that fails sends one
alert and is tried again every 5 seconds.

## Rollback

With `generations.lock` held (`rollback::run`):

1. **Plan.** For each database a generation of the chain changed: the
   snapshot taken before the first install of the chain that changed it, or,
   when the database was in that install's `absent_before`, its removal.
   Whichever comes first in the chain decides. Every snapshot's ledger, and
   the ledger of every registered database left in place, must hold only
   versions the target's record lists; otherwise the plan is refused. A later
   snapshot is never used instead.
2. **Preflight.** The target's file matches its hash and passes the signature
   check; every snapshot passes `quick_check`; free space holds the copies of
   the live databases and two copies of the binary.
3. **Writers.** When databases change: `Services::stop_writers` stops every
   Nucleus launchd job (the jobs with a template in `tools/launchd/`, except
   `caddy` and `generations-supervisor`) with `launchctl bootout`, then waits
   until none is loaded and no process runs `target/release/nucleus`
   (60 seconds). If they do not stop, the jobs it stopped are started again
   and the rollback is refused. Then the restore gate is closed.
4. The live databases are copied into `gen-<rolled back>/replaced-dbs/<time>/`
   and compared with the snapshots (lost writes).
5. `supervisor/nucleus` is set to the target's binary.
6. The journal is written.

Steps 1–6 change nothing that matters when they fail (the copies are
removed, the gate opened, the writers started), and the error is
`NotStarted`: the supervisor keeps the window open, sends one alert, and
tries again after one check interval.

Then the journalled steps (`rollback::resume`): (recovery only) stop the
writers again; close the gate; new authorization epoch; move the target
binary into place; restore each database (or move it aside into
`replaced-dbs/<time>/removed/`); close every open confirmation in `work.db`
(whether or not `work.db` was restored); reconcile the restored queues; update
`state.json`, the generation records and the window (closed as
`rolled_back`); remove generations beyond the limit; open the gate; remove the
journal; start the stopped jobs and restart the resident ones.

**Restore gate.** `memory/restore-in-progress.json`. While it exists, the
`nucleus` binary refuses every command except `generations`, `rollback`,
`self-test`, `schema-versions`, `--version` and help. It is checked for the
root of the running file (`<root>/target/release/nucleus`) and
`NUCLEUS_WORKSPACE_ROOT`. It covers what stopping the launchd jobs does not:
a job that launchd starts after a reboot before the recovery stopped it
again, a `nucleus` command run by the WhatsApp bot, a task worker or a
terminal. An unreadable gate file counts as closed.

**Authorization (§4).** The epoch is incremented before the first database
changes. Confirmations record the epoch they were asked in (`work.db`
migration 13; rows that exist at the migration get 0), and
`open_confirmation` / `claim_confirmation` accept only the current epoch, so
a question a restore brings back is refused even when the restore stopped
before the step that closes the open questions. The decision that claimed a
question runs in a writer process, which the rollback stops before the
epoch changes. The closing step is journalled and repeated by a recovery.

**Reconciliation (§4).** The saved copy of each restored database (taken
with the writers stopped, just before the restore) holds the completion
receipts. `reconcile::RULES` names, per queue table, the key, the condition
under which the saved row proves the action happened, the columns the
restored row takes from it, receipt rows to copy back, and the condition
under which the outcome is unknown:

| Table | Done when the saved row shows | Held (outcome unknown) |
|---|---|---|
| `tasks.db` `task_outbox` (Discord) | `sent` or `unknown`; receipts copied back | a send attempted after the snapshot (more attempts) with no `sent` → `status = 'unknown'` (never sent again) |
| `tasks.db` `tasks` | finished, delivered or delivery queued | running at the restore → `interrupted` with a code-owned error |
| `reminders.db` `reminders` | a later `last_fired_at` | — |
| `reminders.db` `reminder_channels` | no longer `pending` | more attempts, still `pending` → `failed` |
| `reminders.db` `reminder_fires` | (receipts copied back) | — |
| `work.db` `item_messages` | a notice queued to WhatsApp | — |

The writers stay stopped and the gate closed until reconciliation ends, so no
queue is processed before it. The alert lists what was marked done and what
is held. `memory/whatsapp.db` (the outbound queue) is never restored, and the
producers that queue into it with a dedup key (tasks, work notices, alerts)
cannot queue one message twice; reminders queue without a dedup key, which
the `reminders` rules cover.

**Lost writes (footnote 4).** Per database and table: rows added, changed and
removed, matched by the primary key when both versions declare the same one,
else by rowid when both are rowid tables, else by content (then a changed row
counts as removed plus added, with a note). Rows present in both that hold a
value (other than the column default) in a column the snapshot does not have
are reported as `dropped_values` with the column names. A table or database
that cannot be compared is listed with the error as a note; a comparison
never stops a rollback, and the copies in `replaced-dbs/` keep the rows.
FTS virtual tables and their shadow tables are left out.

## The window

The supervisor holds `supervisor.lock`; each pass takes `generations.lock`,
completes a journal if there is one, then reads the window. It exits when no
window and no journal is open.

**Settings (M4).** The supervisor reads `[generations]` on every pass. When
`nucleus.toml` cannot be read, it uses the settings stored in the window
(then `settings.json`, then the defaults) and sends one alert. `generations
supervise|status|keep|rollback-now` take `--dir`; without it the directory
comes from the settings, else from `memory/generations-location`, so they work
with a broken `nucleus.toml`.

**Checks (footnote 2, H7).** Each round, with `check_timeout` per command:

- `nucleus --version`;
- `nucleus self-test --root <root>` (unchanged: settings load, registry
  valid, no ledger ahead of the build, pending migrations rehearsed on a
  copy);
- `service_check` (default `tools/launchd/check.sh --since <window start>`);
- `service-health`: `Services::health` reads `launchctl print` of every job
  whose program is `target/release/nucleus`. The first state the supervisor
  sees in a window is its baseline (stored in `window.json`). A round fails
  when a job is not loaded, a resident job has no process, a job ran and
  exited with a non-zero status since the baseline, or a resident job was
  started twice or more since the baseline.

Check output goes through pipes into buffers of at most 1 MiB per stream
(nothing on disk); the whole process group of a check is killed after it
exits as well as at its deadline (M1). Every round is appended to
`rounds.log` with the window id.

**Rotation (M7).** After a window ends (accepted or rolled back), generations
beyond 3 that are neither installed nor known good are removed.

## Choices kept from the first version

- Generations directory: `[generations] dir`, default `<root>/generations/`.
  It is now compared as a physical path (`physical_path`: `..` and symbolic
  links of existing parts resolved) with `<root>/target` (M2).
- The install runs the candidate's code; the supervisor and every recovery
  run the target's binary; the candidate runs only as a child process.
- Supervisor protocol is now 2 (journal, gate, `--dir`); an install opens a
  window only when the target prints 2.
- Alerts: alert-first, one key per event, `alerts.log`, WhatsApp DM through
  the outbound queue and optional ntfy. New alerts: settings unreadable,
  rollback blocked (retried), rollback interrupted, recovery failed, install
  undone after an interruption.
- Window length, interval, fix inside the window, operator answers: as
  before. `nucleus rollback` with snapshots still previews and refuses
  (approvals of ADR-040 do not exist).

## Signature check (M8)

`Codesign` checks `codesign --verify --strict`, the authority (common name),
then the designated requirement: it must name the code identifier
(`NUCLEUS_CODESIGN_ID`, default `dev.nucleus`, as `tools/build.sh` signs) and
the leaf certificate hash (`certificate leaf = H"…"`), and the file must
satisfy the expected requirement (`codesign --verify --strict -R=…`). The
expected requirement is `NUCLEUS_CODESIGN_REQUIREMENT` when set, else the one
pinned in `<dir>/signing.json`. The first check pins the requirement of the
installed binary (the file the Full Disk Access grant was given to) when it
has that shape, else the first verified build's. A replaced certificate with
the same common name fails until the pin is removed. Not exercised against
the real signing identity or Full Disk Access (by instruction).

## Tests

- `chores/generations` unit tests (24): the earlier ones, plus bounded output
  and descendants killed (M1), `launchctl print` parsing, the requirement
  shape and a real `codesign -R` mismatch on ad-hoc signed copies of
  `/usr/bin/true` (M8), rowid-layout and content comparison and a database
  that cannot be compared (M5), values in added columns (M6), outbox and
  task reconciliation with held rows, reminder reconciliation (H5), service
  health evaluation (H7).
- `chores/generations/tests/flow_it.rs` (25), temporary roots, shell-script
  builds, a fake service manager (records stop, start, restart; refuses a
  stop on request; returns injected service states) and a fake verifier that
  records whether the gate was closed and the writers stopped at each rename
  and can inject a failure there. The earlier 10, plus one per finding:
  H1 supervisor-copy failure leaves the binary unchanged (reproduction A);
  H1 failure after the rename completed by recovery; H1 crash before the
  rename completed from the journal; H2 restore failing on the second
  database resumed by the supervisor (epoch bumped once, confirmations of an
  unrestored `work.db` closed, writers stopped again); H2 failure right after
  the binary rename not abandoned; H3 refused stop changes nothing and is
  retried, and the rename runs with the gate closed and writers stopped; H4
  restored confirmations closed; H5 outbox row sent during the window stays
  sent; H6 database created inside the chain moved aside (reproduction C) and
  a snapshot with an unknown schema refused; H7 crashing service rolls back
  although self-test passes; M3 location file and refused directory change;
  M4 broken `nucleus.toml` (status command, supervisor rollback, alert); M7
  chain limit and rotation at the end; M5/M6 through the full flow
  (reproductions E and F).
- `nucleus/tests/generations_it.rs` (2): unchanged; the real binary now
  speaks protocol 2 and is started with `--dir`.
- `core`: `[generations]` invalid values including `scratch/../target/...`,
  `./target/../target/x` and a symbolic-link alias of `target/` (M2); the
  restore gate; the pipeline test that a confirmation asked in an earlier
  epoch is neither shown, answered nor claimable without the invalidation
  step (H4); the existing work tests (205) with migration 13.
- The review's reproductions (`/tmp/review-043-repro.py`, protocol number
  changed to 2) against the debug binary: A refused before the rename, C
  rolled back with `a.db` moved aside, D refused at load, E reports the
  added-column write, F rolled back.

## Open items

- **ADR-040 approvals.** `nucleus rollback` with snapshots refuses until the
  approval store exists. Grants must record their epoch as confirmations now
  do.
- **Reconciliation coverage.** The rules cover the queues that exist today.
  A new queue table in a registered database needs a rule in
  `reconcile::RULES`; nothing enforces that. Work items rely on ADR-036's own
  checks (remote ref read before a push, own-PR and marked-comment lookups).
- **Plain-language answers on WhatsApp.** As before: the DM chat session can
  run the commands; there is no code-owned interpreter path.
- **Writers outside launchd and the binary.** A process that writes a
  registered database without the `nucleus` binary is not stopped. Every
  write to `tasks.db` and `work.db` goes through the binary (CLAUDE.md
  Rules 13, 14).
- **Interval jobs in the health check** count a failure only when they ran
  after the baseline; a job that never runs in the window is not checked by
  `service-health` (check.sh still checks it is loaded).
- **Self-test cost**, **install of the plist** (paths assume the checkout at
  `__USER_HOME__/Development/nucleus`), **verification on the live system**
  (codesign, new inode, a vault read from a launchd job, a real `launchctl
  bootout`/`bootstrap` cycle, reboot during a window) and **ADR text**
  (ADR-043 status, ADR-030's "Install" paragraph) are unchanged from the first
  version: not done, by instruction.
- **Review L3** (the registry test counts declarations by text) and **L4**
  (narrow test names) are not changed.
