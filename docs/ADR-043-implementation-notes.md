# ADR-043 implementation notes — update generations, snapshots and rollback

Status: implemented on a branch, not installed on the live system. ADR-043 is
still a draft; these notes record the choices made while building it, the
changes made after the two adversarial reviews (`/tmp/review-043.md`,
`/tmp/review-043-r2.md`), and what is still open.

## What was built

| Part | Where |
|---|---|
| Install, window, rollback, self-test, CLI | `chores/generations/` (library `generations`) |
| Journal of the install or rollback in progress | `chores/generations/src/txn.rs` (`<dir>/txn.json`) |
| Reconciliation of queued work after a restore | `chores/generations/src/reconcile.rs` |
| Commands | `nucleus generations install\|supervise\|status\|keep\|rollback-now\|protocol`, `nucleus rollback`, `nucleus self-test`, `nucleus schema-versions`, `nucleus --version` (`nucleus/src/main.rs`) |
| Schema registry | `nucleus_core::migrate::Schema`; one `pub const SCHEMA` next to each database's migrations; the list in `nucleus/src/schemas.rs` |
| Authorization epoch | `core/src/authz_epoch.rs` (`memory/authorization-epoch.json`) |
| Restore gate and writers lock | `core/src/restore_gate.rs` (`memory/restore-in-progress.json`, `memory/writers.lock`); every pool of `nucleus_core::db` and every `backup::sqlite::snapshot` is admitted through it; the early check in `nucleus/src/main.rs` |
| Reminder attempt marks | `reminders.db` migration 9 (`reminder_channels.attempt_started_at`), `chores/reminders` |
| Confirmations bound to an epoch | `work.db` migration 13 (`confirmations.epoch`); `open_confirmation` and `claim_confirmation` take the current epoch |
| Settings | `[generations]` in `nucleus.toml` (`GenerationsConfig`, `load_generations`, `physical_path`); documented in `nucleus.toml.example` |
| Build script | `tools/build.sh` hands the signed copy to `<copy> generations install` instead of `mv` |
| Supervisor job | `tools/launchd/generations-supervisor.plist.example` (reads `memory/generations-location`), `agents.toml` entry |

## How an install runs

1. `tools/build.sh` builds, signs a copy in `target/release/`, verifies it,
   and runs `<copy> generations install --binary <copy> --root <repo>
   --built-at <mtime> [--source-rev <rev>]`.
2. With `memory/generations.lock` held (one lock per workspace, whatever
   `dir` says; review r2 M4), the install checks that the directory belongs
   to this root (`owner.json`; a directory with generations but no owner is
   refused) before anything else (review r2 H1), then completes a
   transaction that a crash left in `txn.json` (see "Journal"). If that
   fails, nothing is installed.
3. When `memory/generations-location` names another directory that has an
   open window or a journal, the install is refused (the `dir` setting
   changed during a window). It then records the directory in
   `memory/generations-location` and the validated settings in
   `settings.json`.
4. It identifies the installed generation by the SHA-256 of
   `target/release/nucleus`; a file that matches no generation is adopted.
5. The candidate must answer `--version` and `schema-versions` within 60
   seconds, or it is not installed.
6. Limits: an install inside an open window that would chain more than
   `chain_max_generations` installs (default 4) is refused. Space is counted
   per file system (`store::SpaceBudget`, review r2 M2): in the generations
   directory the generation's copy, the supervisor copy and the snapshots;
   beside the fixed path the temporary file of the rename; and the reserve
   a later rollback of the chain needs (a copy of the binary beside the
   fixed path; per database twice its size in the generations directory
   for the saved copy and the reconciliation check copy, and twice its size
   beside it for the restored pages and the journal). Each file system must
   keep 64 MiB free (`store::SPACE_MARGIN`) on top.
7. The candidate is copied to `generations/gen-<N>/` with `generation.json`
   (version, build time, source revision, hash, migration versions per
   database, the generation it was installed over, and `absent_before`: the
   registered databases that do not exist yet).
8. Each existing registered database whose ledger lacks a version of the
   candidate is copied with the online backup API and `quick_check` into
   `gen-<previous>/snapshots/for-<N>/`. All or nothing.
9. The rollback target's binary is copied to `generations/supervisor/nucleus`
   (when the target speaks supervisor protocol 2). The window records the
   launchd jobs' state and the boot id as its service baseline now, before
   anything is restarted (review r2 M1).
10. The journal is written and synced. Only then: a verified copy of
    generation N is moved over `target/release/nucleus` by one rename; then
    `state.json`, the superseded window, the new window (with the validated
    settings), the rotation; then the journal is removed. Then the reserve
    is allocated: one file per file system (`<dir>/space-reserve`,
    `target/generations-space-reserve`), `F_PREALLOCATE` or written zeros,
    recorded in `<dir>/reserve.json`. An install without a window drops it.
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
removed last. The journal names its workspace root (physical path);
`txn::recover` first checks the directory's owner and that root, and refuses
a journal of another workspace before any step (review r2 H1). It completes
a journal and runs:

- first in every supervisor pass, before the supervisor compares the
  installed hash with the candidate, so a rollback interrupted after its
  binary rename is completed and never taken for an outside replacement;
- at the start of every install and every `nucleus rollback`.

`generations supervise`, `status`, `keep`, `rollback-now` and `nucleus
rollback` check the owner too, also with an explicit `--dir`.

An install journal whose rename has not happened is completed by doing the
rename; if the generation's file is gone, fails its check, or the installed
file is neither the previous generation nor the candidate, the install is
undone (`InstallAbandoned`, one alert). The supervisor that recovers runs
`supervisor/nucleus`, which the install or rollback set to the target's
binary before writing the journal. The journal carries the settings the
transaction started with; recovery uses them. A recovery that fails sends one
alert and is tried again every 5 seconds.

## Rollback

With `memory/generations.lock` held and no other journal (`rollback::run`):

1. **Plan.** For each database a generation of the chain changed: the
   snapshot taken before the first install of the chain that changed it, or,
   when the database was in that install's `absent_before`, its removal.
   Whichever comes first in the chain decides. A live database whose actual
   ledger holds only versions the target knows is left in place, whatever
   the records say (review r2 H4): a database created during the window
   with an unchanged schema keeps its data, and a candidate that never ran
   its pending migration does not cost the writes made since (the first
   review's observation B). Every snapshot's ledger, and the ledger of every
   registered database left in place, must hold only versions the target's
   record lists; otherwise the plan is refused. A later snapshot is never
   used instead. A plan with no action is a binary-only rollback: no
   writer stopped, no new epoch.
2. **Preflight.** The target's file matches its hash and passes the
   signature check; every snapshot passes `quick_check`; every file system
   has the space the rollback writes there (`rollback::budget`, review r2
   M2): the binary's temporary copies beside the fixed path and beside
   `supervisor/nucleus`; each live database's saved copy (and, when
   `replaced-dbs/` is on another file system than the database, the copy
   that moves it aside: `snapshot::move_aside` copies across file systems);
   per restore, the snapshot's size plus its growth over the live file
   beside the database (pages written through the journal or WAL), and the
   snapshot's size in the generations directory for the reconciliation
   check. The reserve counts as free here.
3. **Journal first** (review r2 H2). `Services::writers` lists the loaded
   writer jobs, and the journal is written with that list (phase
   `preparing`) before the first job is stopped.

**Preparing** (only when databases change). The listed jobs are stopped
(`launchctl bootout`; a job already unloaded counts as stopped); the gate is
closed and the writers lock taken exclusively (see below), waiting at most
`writer_stop_timeout` (default 60 s); the reserve is released and the space
checked again without it; the live databases are copied into
`gen-<rolled back>/replaced-dbs/<time>/` (each with its time) and compared
with the snapshots (lost writes); the reconciliation runs on a temporary
copy of each snapshot against the saved copy (review r2 H5);
`supervisor/nucleus` is set to the target's binary; the phase becomes
`applying`. A failure here, or a crash found later by a recovery, is undone
(`rollback::abort_preparing`): gate opened, lock released, copies removed,
reserve allocated again, the listed jobs started, journal removed; the error
is `NotStarted`, the window stays open, one alert, retried after one check
interval. When a job cannot be started, the journal stays and every recovery
tries again.

**Applying** (`rollback::resume`): (recovery only) jobs loaded meanwhile (a
reboot) are added to the journal, every listed job is stopped again, the
gate closed and the lock taken again; new authorization epoch; move the
target binary into place; restore each database (or move it aside into
`replaced-dbs/<time>/removed/`); close every open confirmation in `work.db`
(whether or not `work.db` was restored); reconcile the restored queues;
update `state.json`, the generation records and the window (closed as
`rolled_back`) and drop the reserve; remove generations beyond the limit;
open the gate and release the lock; phase `restarting`.

**Restarting**: start the listed jobs and restart the resident ones. The
journal is removed only when every listed job is loaded again (review r2
H2). Otherwise the rollback's alert says that starting them failed, the
journal stays, and the next supervisor pass retries (`recovery failed` alert
once, then `services started` when it works).

**Restore gate and writers lock** (`core/src/restore_gate.rs`, review r2
H3). Two files under `<root>/memory/`:

- `writers.lock`. The first time a process opens a database under
  `<root>/memory/` through `nucleus_core::db::open`/`open_read_only` (or
  copies one with `backup::sqlite::snapshot`), it takes a shared `flock` on
  it and keeps it until it exits. The root comes from the database path, so
  `--workspace-root`, `.env` and relative paths are covered. The rollback
  takes the lock exclusively before it copies anything, so it waits until
  every such process has exited, whatever its command line, executable path
  or parent. This replaces the `ps` scan of the first version, which missed
  relative and `PATH` invocations; there is no process enumeration left to
  fail.
- `restore-in-progress.json` (the gate). The rollback closes it (synced) in
  the same call that then waits for the exclusive lock. A process asking for
  the shared lock while the gate is closed or the lock is held exclusively
  is refused. A process admitted earlier is checked again before every
  connection its pool hands out (sqlx `after_connect` and `before_acquire`
  hooks), that is before every transaction; when the gate is closed it
  exits at once with status 75. sqlx retries a failing hook until its
  acquire timeout instead of returning the error, so exiting is what keeps
  the process from blocking the restore; its writes committed before that
  precede the restore's copies, because the exclusive lock is taken only
  after it is gone. The restoring process is always admitted. The window
  supervisor gives up its shared lock after each alert it delivers.

`restart_services = false` disables only the launchd stop and start; the
lock and the gate apply in every case. The early check in
`nucleus/src/main.rs` still refuses non-exempt commands at start, for a
clear message. An unreadable gate file counts as closed.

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
| `reminders.db` `reminder_channels` | no longer `pending`, or the reminder fired after the snapshot | more attempts, or an attempt started with no outcome (`attempt_started_at`), still `pending` → `failed` |
| `reminders.db` `reminders` | a later `last_fired_at` | — |
| `reminders.db` `reminder_fires` | (receipts copied back) | — |
| `work.db` `item_messages` | a notice queued to WhatsApp | — |

Each rule lists the columns its predicates name; on both sides a column the
layout does not have reads as NULL (a value that version cannot hold), so
the rules work with every valid older layout (review r2 H5;
`delivery_queued_at` exists from tasks migration 3). A hold needs its first
column in the restored layout. The rules run first on copies during the
preparing phase; a rule that fails there stops the rollback before it
changes anything, with the services running.

Unchanged counters are not proof that nothing happened (review r2 H6). The
reminders worker commits `attempt_started_at` on each channel before the
external action (the session of a skill-fire, the message, the invite);
`record_channel_fire` clears it. A pending channel that still has it at the
next tick belongs to an attempt interrupted between the action and its
receipt: the worker holds it (`failed`, a code-owned text, an audit row) and
never repeats it, and a due reminder with no pending channel left advances
to its next occurrence. The rollback holds such a row the same way. A saved
`reminders.db` from before migration 9 cannot tell an attempt in flight from
none, so every pending channel of a reminder that was due when the copy was
taken is held.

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

**Settings (M4, r2 M3).** The supervisor reads `[generations]` on every
pass. When `nucleus.toml` cannot be read, it uses the settings stored in the
window (then `settings.json`, then the defaults) and sends one alert.
`generations supervise|status|keep|rollback-now` and `nucleus rollback` take
`--dir`; without it the directory is the recorded one
(`memory/generations-location`) when a window or a journal is open there and
the configured one differs, else the configured one, else the recorded one.
So they work with a broken `nucleus.toml`, and an edit of `dir` during a
window does not send an answer to an empty directory. The supervisor lock is
workspace-scoped too (`memory/generations-supervisor.lock`).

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
  started twice or more since the baseline. The baseline is read by the
  install before it restarts anything, with the boot id (`kern.boottime`);
  after a reboot, or when a job's counter is below its baseline, every run
  counts (review r2 M1).

Check output goes through pipes into buffers of at most 1 MiB per stream
(nothing on disk); the whole process group of a check is killed after it
exits as well as at its deadline (M1). Every round is appended to
`rounds.log` with the window id.

**Rotation (M7).** After a window ends (accepted or rolled back), generations
beyond 3 that are neither installed nor known good are removed, and the
space reserve is dropped.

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

- `chores/generations` unit tests (27): the earlier ones, plus bounded output
  and descendants killed (M1), `launchctl print` parsing, the requirement
  shape and a real `codesign -R` mismatch on ad-hoc signed copies of
  `/usr/bin/true` (M8), rowid-layout and content comparison and a database
  that cannot be compared (M5), values in added columns (M6), outbox and
  task reconciliation with held rows, reminder reconciliation (H5), service
  health evaluation (H7).
- `chores/generations/tests/flow_it.rs` (37, and one child-process helper that runs only when a test starts it), temporary roots, shell-script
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

Second review (`/tmp/review-043-r2.md`), one regression test per finding,
from the review's reproduction where it had one. The fake service manager
now keeps which jobs are loaded (a second stop finds nothing to unload, a
start loads them), can fail a start, can crash inside a stop, and returns a
boot id (review r2 L2).

| Finding | Test |
|---|---|
| H1 | `flow_it::r2_h1_a_root_never_recovers_or_supervises_another_workspaces_directory` (reproduction I: B configured with A's directory; also `supervise --dir`, `recover`, a copied journal) |
| H2 | `flow_it::r2_h2_a_crash_after_the_jobs_stopped_is_undone_and_they_run_again`, `flow_it::r2_h2_the_journal_stays_until_every_stopped_job_runs_again` |
| H3 | `flow_it::r2_h3_a_writer_started_by_any_path_keeps_the_restore_from_starting`, `flow_it::r2_h3_an_admitted_writer_stops_writing_when_the_gate_closes` (a child process started as `./bin/nucleus` writes through `nucleus_core::db::open`); `restore_gate::tests` |
| H4 | `flow_it::r2_h4_a_database_created_with_an_unchanged_schema_keeps_its_data` (reproduction G) |
| H5 | `flow_it::r2_h5_reconciliation_works_with_an_older_tasks_layout`, `flow_it::r2_h5_a_reconciliation_that_cannot_run_changes_nothing`, `reconcile::tests::r2_h5_every_rule_runs_on_a_layout_with_only_its_key` |
| H6 | `reconcile::tests::r2_h6_a_send_without_its_receipt_is_held`, `reminders store::tests::h6_an_attempt_interrupted_before_its_receipt_is_held_not_repeated` |
| M1 | `window::tests::m1_a_failed_interval_run_after_a_reboot_counts`, `flow_it::r2_m1_a_failure_before_the_first_round_counts` |
| M2 | `flow_it::r2_m2_space_is_counted_per_file_system_and_reserved_for_the_window` |
| M3 | `flow_it::r2_m3_bare_rollback_works_with_broken_settings_and_follows_the_open_window` (reproduction H) |
| M4 | `flow_it::r2_m4_installs_into_two_directories_of_one_workspace_are_serialized` |

The CLI reproductions of the second review against the debug binary: G
rolled back with `a.db` kept and epoch 0; H `nucleus rollback` exits 0 with
the stored settings; I refused with B's binary unchanged. The first review's
A–F still pass; B now keeps the write made with the unchanged schema.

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
- **Writers outside the Rust code.** A process that writes a registered
  database without `nucleus_core::db` (the TypeScript bot, `sqlite3`) is
  not admitted through the writers lock. Every write to `tasks.db` and
  `work.db` goes through the binary (CLAUDE.md Rules 13, 14); the bot
  writes `whatsapp.db`, which is never restored.
- **A writer that never exits.** A process outside launchd that keeps a
  database open and makes no transaction (it would exit at its next one)
  keeps the restore waiting; the rollback then does not start and is
  retried every interval, with the services running.
- **Progress checks.** A resident job that stays alive but stops working is
  seen only by `service_check`; `service-health` reads launchd's state.
- **The reserve** is allocated after the install's journal is removed; when
  that allocation fails the install still succeeds and says so, and the
  rollback checks the space again before it starts. Database growth beyond
  the reserve during the window is found by that check (the rollback then
  does not start and is retried).
- **A held reminder** is listed in the alert (rollback) or in the reminder's
  history (worker); firing it again is the operator's action.
- **Interval jobs in the health check** count a failure only when they ran
  after the baseline (read before the install's restart); a job that never
  runs in the window is not checked by `service-health` (check.sh still
  checks it is loaded).
- **Self-test cost**, **install of the plist** (paths assume the checkout at
  `__USER_HOME__/Development/nucleus`), **verification on the live system**
  (codesign, new inode, a vault read from a launchd job, a real `launchctl
  bootout`/`bootstrap` cycle, reboot during a window) and **ADR text**
  (ADR-043 status, ADR-030's "Install" paragraph) are unchanged from the first
  version: not done, by instruction.
- **Review L3 / r2 L1** (the registry test counts declarations by text) and
  **L4** (narrow test names) are not changed.
