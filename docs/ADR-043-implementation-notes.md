# ADR-043 implementation notes — update generations, snapshots and rollback

**Withdrawn 2026-12-07 (ADR-052, sixth round).** The code these notes
describe was removed; see the status note in
[ADR-043](ADR-043-update-generations-and-rollback.md).

**2026-12-05 update.** ADR-040 was withdrawn. References below to tool
approval requests, delete escalations, reminder-command authorization, and
the session write sandbox describe the earlier implementation. Dashboard
operator authentication uses `[operator_auth]` and `nucleus operator-auth`.
2026-12-09 (ADR-052, ninth round): the dashboard's operator authentication
was removed; `[operator_auth]` is retired and `nucleus operator-auth` is gone.


Status: implemented 2026-11-12, not installed on the live system. These
notes record the choices made while building ADR-043, the changes made
after the three adversarial reviews, and what is still open.

## What was built

| Part | Where |
|---|---|
| Install, window, rollback, self-test, CLI | `chores/generations/` (library `generations`) |
| Journal of the install or rollback in progress | `chores/generations/src/txn.rs` (`<dir>/txn.json`) |
| Reconciliation of queued work after a restore | `chores/generations/src/reconcile.rs` |
| Commands | `nucleus generations install\|supervise\|status\|keep\|rollback-now\|protocol`, `nucleus rollback`, `nucleus self-test`, `nucleus schema-versions`, `nucleus --version` (`nucleus/src/main.rs`) |
| Schema registry | `nucleus_core::migrate::Schema`; one `pub const SCHEMA` next to each database's migrations, passed to `migrate::migrate`; the list in `nucleus/src/schemas.rs`, installed by `main` as the process's registry (`migrate::install_registry`) |
| Supervisor protocol and state probe | `chores/generations/src/protocol.rs`, `nucleus generations accepts-state`, the pinned format manifest `chores/generations/tests/protocol/3.txt` |
| Unfinished Rust migration steps | `schema_migration_attempts` in every database that ran a Rust step (`nucleus_core::migrate::ATTEMPTS_TABLE`) |
| Authorization epoch | `core/src/authz_epoch.rs` (`memory/authorization-epoch.json`), shared with ADR-040 since the integration: counter, random token, start, MAC under the approvals key |
| Restore gate, writers lock and writer registry | `core/src/restore_gate.rs` (`memory/restore-in-progress.json`, `memory/writers.lock`, `memory/writers.d/<pid>.lock`); every pool of `nucleus_core::db` and every `backup::sqlite::snapshot` is admitted through it; the early check in `nucleus/src/main.rs` |
| Reminder attempt marks | `reminders.db` migration 10 (`reminder_channels.attempt_started_at`), `chores/reminders` |
| Confirmations bound to an epoch | `work.db` migration 15 (`confirmations.epoch`); `open_confirmation` and `claim_confirmation` take the current epoch |
| Settings | `[generations]` in `nucleus.toml` (`GenerationsConfig`, `load_generations`, `physical_path`); documented in `nucleus.toml.example` |
| Build script | `tools/build.sh` hands the signed copy to `<copy> generations install` instead of `mv` |
| Supervisor job | `tools/launchd/generations-supervisor.plist.example` (reads `memory/generations-location`), `agents.toml` entry |

## How an install runs

1. `tools/build.sh` builds, signs a copy in `target/release/`, verifies it,
   and runs `<copy> generations install --binary <copy> --root <repo>
   --built-at <mtime> [--source-rev <rev>] [--without-window]`
   (`--without-window` only with `NUCLEUS_INSTALL_WITHOUT_WINDOW=1`).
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
   a later rollback of the whole chain needs (review r3 M1). The reserve
   is `rollback::budget` over every action the chain's records allow
   (`Plan::considered`: each database's earliest snapshot, at the
   snapshot's size, or its removal), plus this install's own snapshots at
   the live size they are about to be copied at: the target binary's
   copies beside the fixed path and `supervisor/nucleus`; per database the
   saved copy, the restored pages and growth beside the live file, and the
   reconciliation check copy. Each file system must keep 64 MiB free
   (`store::SPACE_MARGIN`) on top.
7. The candidate is copied to `generations/gen-<N>/` with `generation.json`
   (version, build time, source revision, hash, migration versions per
   database, the generation it was installed over, and `absent_before`: the
   registered databases that do not exist yet).
8. Each existing registered database whose ledger lacks a version of the
   candidate is copied with the online backup API and `quick_check` into
   `gen-<previous>/snapshots/for-<N>/`. All or nothing.
9. The rollback target must be able to supervise the window (review r3
   H1): it must print supervisor protocol 3 (`generations protocol`), and
   it must read, with its own strict readers, the exact `window.json`,
   install journal, `settings.json`, `state.json` and `generation.json`
   this install writes, plus a rollback journal of each phase, a snapshot
   set, a reserve record and an owner record with every optional field set
   (`generations accepts-state --dir <probe>`, `protocol::target_accepts`).
   Otherwise the install is refused and nothing is installed
   (`install::NoSupervisor`; the message names `--without-window`); with
   `--without-window` it installs without a window. This also applies to
   an adopted binary from before ADR-043. Then the target's binary is
   copied to `generations/supervisor/nucleus`. The window records the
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

Since ADR-049 package C1 (supervisor protocol 4), between steps 7 and 8 the
install writes the journal in phase `preparing` with the list of loaded
writer jobs, stops them, and waits until no process of
`target/release/nucleus` runs except itself and the detached task workers
(`[install] wait_timeout`, default 5 minutes; when it passes,
the jobs start again and nothing is installed). After the rename the
journal moves to `restarting`, the listed jobs are started, and the journal
is removed once all are loaded; step 11 restarts no job. A database that a
newer build migrated is refused by every process built with the schema
fence (`migrate::SchemaAhead`). Since the C1 fix round the install also
closes the restore gate as an install gate (kind `install`, with the
processes it lets through) from before the stop until after the binary
moved, starts a guard that undoes an install whose installer ended while
preparing, and handles SIGINT, SIGTERM and SIGHUP while it prepares. A
rollback to a build of supervisor protocol 3 writes its journal and the
window under protocol 3 (same format). Details, the recovery of each phase and the
changes for a live instance: `ADR-049-implementation-notes.md`, "Package
C1: the install stops and waits".

A failure before the rename (steps 2–10 up to the rename, including a failed
signature check of the copy) removes the generation and its snapshots and
leaves `target/release/nucleus` unchanged. A failure after the rename leaves
the journal; the install starts the supervisor, says the install did not
finish, and the supervisor completes the remaining steps.

## Supervisor protocol (review r3 H1)

`store::PROTOCOL` (3; 4 since ADR-049 package C1) names the formats of every file a supervisor reads
and the recovery behavior that goes with them (workspace locks, journal
phases, gate and writers lock, writer registry). `window.json` and
`txn.json` carry a `protocol` field; `store::read_versioned` refuses a file
of another protocol (an older one has no field: "protocol 2 or earlier")
without changing it, and names the binary that completes it
(`supervisor/nucleus generations supervise`, which the launchd job runs).
So an install refuses to start while an older journal or an open window of
an older protocol exists, and recovery never acts on one. Every persisted
type refuses unknown fields (`deny_unknown_fields`), so a reader of an
older format fails on a newer file instead of reading part of it.

`protocol::manifest` lists every JSON key path of every persisted type
(with the values of the tag fields). `protocol::tests` pins the manifest
of each protocol in `chores/generations/tests/protocol/<n>.txt` and never
rewrites an existing file: a change of a persisted format fails that test
until `PROTOCOL` is raised and a new file is written
(`UPDATE_PROTOCOL_MANIFEST=1`).

There is no bridge that lets an older supervisor read newer files. An
upgrade across protocols is an install without a window, chosen by the
operator; the first install after this change (over a protocol 2 or a
pre-ADR-043 build) is such an install.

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
   Whichever comes first in the chain decides; these are the plan's
   `considered` actions. A live database is left in place only when it is
   proved unchanged for the target (reviews r2 H4, r3 H3): its ledger holds
   only versions the target knows; `schema_migration_attempts` holds no
   version the target does not know; and, when its ledger is still the
   snapshot's, its schema (`schema::fingerprint`: every table, index, view
   and trigger with its SQL, without the two ledgers) is the snapshot's. So
   a database created during the window with an unchanged schema keeps its
   data, a candidate that never ran its pending migration does not cost the
   writes made since (the first review's observation B), and a Rust step
   that changed the database without its ledger row is restored. Every
   snapshot's ledger, and the ledger and unfinished steps of every
   registered database left in place, must hold only versions the target's
   record lists; otherwise the plan is refused. A later snapshot is never
   used instead.

   This answer holds only while no writer runs (review r3 H2). A plan with
   any considered action is quiesced: the rollback stops the writers,
   closes the gate and takes the writers lock, plans again, and keeps all
   three until its records are written, so the binary moves with no writer
   running. In the applying phase, while nothing has changed yet, the plan
   is made once more immediately before the binary moves, also by a
   recovery; a difference undoes the preparation (`NotStarted`, window
   decides again). Only a chain with no snapshot and no created database is
   binary-only without stopping anything. A quiesced plan that ends with no
   action changes no database and starts no new epoch.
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

**Preparing** (quiesced rollbacks). The listed jobs are stopped
(`launchctl bootout`; a job already unloaded counts as stopped); the gate is
closed and the writers lock taken exclusively (see below), waiting at most
`writer_stop_timeout` (default 60 s), then stopping registered writers that
stay (review r3 M2); the plan is made again; the reserve is released and the
space checked again without it; the live databases are copied into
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
- `writers.d/<pid>.lock` (the writer registry, review r3 M2). Before it
  takes the shared lock, a process creates its own file there with its pid
  and command line and holds an exclusive `flock` on it while it holds the
  shared lock (both are dropped together). A registry file whose lock can
  be taken belongs to an exited process and is removed. When the restore's
  wait (`writer_stop_timeout`) runs out, every registered writer still
  running is sent SIGTERM (`TERM_GRACE`, 10 s), then SIGKILL (`KILL_GRACE`,
  5 s); the lock of the file is checked again immediately before each
  signal, so a pid of an exited process is never signalled. The processes
  signalled are kept in the journal (`terminated`) and named in the
  rollback alert. A holder that is not registered (a process that took the
  lock without `nucleus_core`) cannot be stopped: the rollback gives up at
  once, changes nothing, and the error says so; it is retried every
  interval.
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

The gate has an owner (ADR-047 review H1): `close` and `acquire_exclusive`
refuse a gate another transaction holds, `open(root, txn)` removes only the
gate its own transaction closed, and the undo path opens it only when it is
its own (`open_if_own`). `acquire_exclusive` also refuses while the machine
carries the ADR-047 move fence (`memory/move-fence.json`): a rollback on a
fenced machine does not start. The fence counts as a closed gate for every
writer and the early check; only `nucleus deploy move` (the one `deploy`
subcommand exempt from the early check) sets and lifts it.

**Authorization (§4).** The epoch is incremented before the first database
changes. Confirmations record the epoch they were asked in (`work.db`
migration 15; rows that exist at the migration get 0), and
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
`reminders.db` from before migration 10 cannot tell an attempt in flight from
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

The first failed round queues one notice with the check names, a fix or
rollback recommendation and the exact command. A failed final round closes
the window and retains its rollback target, chain and reserve. `nucleus
rollback` uses that chain as long as its candidate is still installed. A fix
joins the chain and uses the known-good supervisor. Only an explicit operator
decision can start rollback. A journal left by an interrupted transaction is
still recovered first.

Protocol 5 protects new windows from a supervisor that uses the old policy.
The window and journal formats remain readable under protocol 4. Before
upgrading from protocol 4, settle any open window. The first protocol 5
install requires `--without-window` and the applicable Mac checkpoint or
verified external return backup. It stages the protocol 5 supervisor for
journal recovery. The next install can open a window.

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
- An install opens a window only when the target prints the current
  supervisor protocol and reads this build's
  state.
- Alerts: alert-first, one key per event, `alerts.log`, WhatsApp DM through
  the outbound queue and optional ntfy. New alerts: settings unreadable,
  rollback blocked (retried), rollback interrupted, recovery failed, install
  undone after an interruption.
- Window length, interval, fix inside the window, operator answers: as
  before. `nucleus rollback` previews the rollback and asks for terminal
  confirmation.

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

## Linux (ADR-047 nodes)

The macOS parts are in `chores/generations/src/deps/macos.rs`, built only on
macOS: `Codesign`, `LaunchdServices` and the boot time from `kern.boottime`.
`deps::signature_verifier`, `deps::job_services` and `deps::boot_id` choose
the implementation per operating system. macOS behaviour is unchanged.

On Linux:

- **No code signing.** `[generations] verify_signature = true` selects
  `GenerationHash`: a file passes when its SHA-256 is the recorded hash of a
  stored generation. It runs where `Codesign` runs: on the copy that is
  renamed over the installed binary and on a rollback target, both made
  from a stored generation, so a changed copy or a file that never was a
  generation is refused. `tools/build.sh` skips the identity check and the
  signing on Linux, prints the build's hash instead of a signature, fails
  when the installed file does not have the build's hash after the install,
  and skips the launchd job check.
- **systemd user units.** `[generations] restart_services = true` selects
  `SystemdServices` (`deps/systemd.rs`). A Nucleus job is a unit
  `<name>.service` in `$XDG_CONFIG_HOME/systemd/user` (default
  `~/.config/systemd/user`) whose template `tools/systemd/<name>.service.example`
  exists. What it runs and its state come from `systemctl --user show`
  (drop-ins included). Resident means not `Type=oneshot` and a `Restart=`
  other than `no`; the install restarts the resident units that run the
  installed binary (`systemctl --user restart`). A restore stops every
  running Nucleus job except the supervisor's, a job with a `<name>.timer`
  together with its timer, and starts them again (a timer job through its
  timer only).
- **The window's service check** reads the same fields as on macOS. `pid` is
  `MainPID`; `last_exit` is `ExecMainStatus` after a normal exit and -1 after
  a signal. The counter differs: for a resident unit it is `NRestarts` (the
  automatic restarts; a manual restart sets it to 0), for any other unit it
  is `ExecMainStartTimestampMonotonic`, which grows with every start. The
  check uses the counter only to see a start since the baseline (any unit)
  and two or more restarts (a resident unit), so both serve. One difference
  remains: systemd resets `ExecMainStatus` when it restarts a resident unit,
  so a single crash followed by an automatic restart passes on Linux, where
  launchd reports the crash's exit code; two restarts fail on both.
- **Boot identity** is `/proc/sys/kernel/random/boot_id`. The boot time in
  `/proc/stat` (`btime`) was not used: the kernel computes it from the clock
  at every read, so a clock correction would change it and the window would
  treat it as a reboot and count every earlier run.
- **Supervisor job:** `tools/systemd/nucleus-generations-supervisor.service.example`
  and `.timer.example` (every minute and one minute after boot), the
  counterpart of the launchd plist. `TimeoutStartSec=infinity` and
  `KillMode=process`, so systemd neither stops a supervisor during its window
  nor kills one the install started.
- **Reserve files** are allocated with `posix_fallocate` instead of written
  zeros.

Tests: `deps::systemd` (show parsing, the window state of a unit, health and
restart, stop and start with timers, against a fake `systemctl`; they run on
macOS as well), `deps` (boot identifier file, the boot identifier of the
running machine, `GenerationHash`, and on Linux that the verifier is the
hash check), and `tools/tests/test-build.sh` (the Linux path with a fake
`uname`). Not run against a real systemd user manager.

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
  speaks the current supervisor protocol and is started with `--dir`.
- `core`: `[generations]` invalid values including `scratch/../target/...`,
  `./target/../target/x` and a symbolic-link alias of `target/` (M2); the
  restore gate; the pipeline test that a confirmation asked in an earlier
  epoch is neither shown, answered nor claimable without the invalidation
  step (H4); the existing work tests (205) with migration 13 (now 15).
- The review's reproductions A to F (protocol number changed to 2) against
  the debug binary: A refused before the rename, C
  rolled back with `a.db` moved aside, D refused at load, E reports the
  added-column write, F rolled back.

Second review, one regression test per finding,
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
| M3 | `flow_it::r2_m3_rollback_now_works_with_broken_settings_and_follows_the_open_window` |
| M4 | `flow_it::r2_m4_installs_into_two_directories_of_one_workspace_are_serialized` |

The CLI reproductions of the second review against the debug binary: G
rolled back with `a.db` kept and epoch 0; H `nucleus rollback` exits 0 with
the stored settings; I refused with B's binary unchanged. The first review's
A–F still pass; B now keeps the write made with the unchanged schema.

## Manual rollback

`nucleus rollback` checks the caller's origin the same way as
`nucleus generations epoch --bump`. It previews the writes that may be
lost and waits for the operator to type `rollback` at the terminal.
`--yes` supplies confirmation from the operator's terminal. Restoring
snapshots bumps the epoch and invalidates outstanding confirmations.

## macOS update from supervisor protocol 4 to 5

Run these steps from the live checkout in the operator's own terminal.
Use the installed launchd prefix in the commands below. The default is
`dev.nucleus`.

1. Save the current generation status, launchd jobs, configuration, and
   checkout revision.

   ```sh
   mkdir -p ~/nucleus-upgrade-record
   ./target/release/nucleus generations status > ~/nucleus-upgrade-record/generations-before.txt
   launchctl list | grep nucleus > ~/nucleus-upgrade-record/jobs-before.txt
   cp nucleus.toml ~/nucleus-upgrade-record/nucleus.toml.before
   git rev-parse HEAD > ~/nucleus-upgrade-record/head-before.txt
   ```

2. Run `./target/release/nucleus backup run --check` and
   `./target/release/nucleus backup status`. Continue once the run and
   the backup check have passed.
3. Preview removal of the retired job with
   `./tools/launchd/install.sh --dry-run --remove-job services-check`.
   Check that it names the expected job and plist, then run
   `./tools/launchd/install.sh --remove-job services-check`. To restore
   this job while running the old release, use the old checkout's
   `./tools/launchd/install.sh --jobs services-check`.
4. Merge the reviewed update into `main` with
   `git merge --no-ff <reviewed-branch>` and verify the result with
   `git log --oneline -1`. Move any settings from
   `[approvals.dashboard]` to `[operator_auth]` before installing
   (2026-12-09, ADR-052 ninth round: both sections are retired). Remove
   the retired `[approvals]` and `[sandbox]` sections when ready. Keep the
   saved configuration in case you return to the previous release.
5. Install the signed binary without a check window. Protocol 4 cannot
   supervise a protocol 5 window. The verified backup from step 2 is the
   external return backup for this command.

   ```sh
   NUCLEUS_INSTALL_WITHOUT_WINDOW=1 NUCLEUS_EXTERNAL_RETURN_BACKUP=1 ./tools/build.sh
   ```

   On error, check `generations status` and the installed generation
   before proceeding. A post-install job check can fail after the new
   binary is in place.
6. Immediately restart the WhatsApp bot. The old bot calls a command that
   the new binary removed.

   ```sh
   launchctl kickstart -k gui/$(id -u)/dev.nucleus.whatsapp
   tail -n 50 memory/whatsapp.log
   ```

   Check the connection and send a DM from the paired phone to verify that
   a session starts and replies.
7. Run `./target/release/nucleus needs-you preview`,
   `./target/release/nucleus reminders list`, and
   `./target/release/nucleus generations status`. Check the reminder log
   after the next tick. Compare `launchctl list | grep dev.nucleus` with
   the saved jobs. The new generation should be installed with no open
   window, and the WhatsApp and dashboard jobs should have PIDs.
8. Run `npm run build` in `nucleus-dashboard/web`, then return to the
   checkout root. Check Home, Blocked, Reminders, Skills, and Work in the
   dashboard.
9. Save the old standalone delete guard if installed. Build and install the
   replacement from `target/install-build`. The Nucleus install clears
   standalone binaries from `target/release`.

   ```sh
   cp ~/.local/share/nucleus/hooks/delete-guard ~/nucleus-upgrade-record/delete-guard.before
   ./tools/build.sh -p delete-guard
   tools/hooks/install-delete-guard.sh --binary target/install-build/delete-guard
   ./target/release/nucleus delete-guard check --cwd /tmp --session install-check -- rm -r ~/nucleus-upgrade-record
   ```

   Expect the check to refuse the delete and show the target list and a
   token. End the check there. The installer reports that the legacy
   delete-guard configuration is no longer read.
10. Run `tools/hooks/uninstall-approvals.sh --dry-run`. Review any listed
    changes before running it without `--dry-run`. Keep the old approval,
    service-watch, and reminder-command stores and hook files until the
    old release is no longer a rollback target.

To return after step 5, run `./target/release/nucleus rollback`, read the
write-loss preview, and type `rollback`. Restart the WhatsApp bot again
afterward. The updated bot works with the previous binary. Before reverting
the checkout merge, verify that the previous generation is installed.
`git revert -m 1 HEAD` reverts the merge if it is still HEAD. Restore the
saved configuration if you edited it, rebuild the dashboard from the old
checkout, reinstall the old guard if needed, and restore the old
`services-check` job if it was loaded before the update.

## Open items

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
- **A writer that never exits.** Handled since review r3 M2 for every
  process admitted through `nucleus_core` (SIGTERM, then SIGKILL, bounded).
  A process that holds `memory/writers.lock` without registering still
  keeps the restore from starting; nothing in the code base does that.
- **Progress checks.** A resident job that stays alive but stops working is
  seen only by `service_check`; `service-health` reads launchd's state.
- **The reserve** is allocated after the install's journal is removed; when
  that allocation fails the install still succeeds, keeps the reserve it
  had, says so and alerts, and the rollback checks the space again before
  it starts. Database growth beyond the reserve during the window is found
  by that check (the rollback then does not start and is retried). No test
  uses a real second volume; the per-device accounting is tested on one.
- **A held reminder** is listed in the alert (rollback) or in the reminder's
  history (worker); firing it again is the operator's action.
- **Interval jobs in the health check** count a failure only when they ran
  after the baseline (read before the install's restart); a job that never
  runs in the window is not checked by `service-health` (check.sh still
  checks it is loaded).
- **Self-test cost**, **install of the job** (generated from
  `tools/jobs.toml`, `{root}` the checkout), and **verification on the live
  system** (codesign, new inode, a vault read from a launchd job, a real
  `launchctl bootout`/`bootstrap` cycle, reboot during a window): not done,
  by instruction.
- **Review L3 / r2 L1 / r3 L1**: the source-text count is gone. Every store
  migrates through `migrate::migrate(pool, &SCHEMA)`; the `nucleus` binary
  installs `schemas::ALL` as the registry at start, and `migrate` refuses a
  schema that is not the registered entry for its database (same versions
  and names). The tests migrate every registered schema on a fresh
  database and compare the real ledger with the schema's versions, and
  open the stores through their public open functions with the registry
  installed. A store whose open function is private is covered only by the
  runtime refusal. **L4** (narrow test names) is not changed.
- **Cross-version tests** run the real current binary as the target, and
  the reviewer's protocol 2 build through the ignored
  `r3_h1_install_over_a_real_previous_build` with `NUCLEUS_PREV_BIN` set.
  No older build is built by the test suite.

Third review, one regression test per finding,
from the review's reproduction where it had one.

| Finding | Change | Test |
|---|---|---|
| H1 | Protocol 3; `protocol` field in `window.json` and `txn.json`; strict readers; the install has the target read the exact files (`accepts-state`) and refuses otherwise (`--without-window` to override); older journals and windows are refused unchanged; pinned format manifest | `protocol::tests::r3_h1_*` (2), `flow_it::r3_h1_a_target_that_cannot_read_the_new_state_refuses_the_install`, `flow_it::r3_h1_an_older_journal_or_window_is_left_to_the_binary_that_wrote_it`, `generations_it::r3_h1_the_real_target_reads_this_builds_state_and_refuses_newer_state`, `generations_it::r3_h1_install_over_a_real_previous_build` (ignored; run with the reviewer's protocol 2 build: refused, then installed with `--without-window`) |
| H2 | Quiesced rollback for any considered action; plan again under the writers lock; plan checked again before the binary moves, also in recovery | `flow_it::r3_h2_a_migration_after_the_first_plan_is_seen_by_the_plan_under_the_writers_lock` (the reproduction), `flow_it::r3_h2_a_compatible_database_is_decided_with_the_writers_stopped`, `flow_it::r3_h2_a_recovery_checks_the_plan_again_before_the_binary_moves` |
| H3 | `schema_migration_attempts` written before a Rust step and removed with its version row; the plan's unchanged proof (attempts, schema fingerprint) | `migrate::tests::r3_h3_a_rust_step_leaves_durable_evidence_until_its_version_is_recorded`, `flow_it::r3_h3_a_committed_rust_migration_without_its_ledger_row_is_restored` (the reproduction), `flow_it::r3_h3_a_structure_change_without_any_ledger_evidence_is_restored` |
| M1 | Reserve = whole rollback of the chain at the snapshots' sizes; resized in place; failure keeps the old reserve and alerts | `flow_it::r3_m1_a_fix_after_a_shrinking_migration_keeps_the_whole_reserve` (the reproduction), `flow_it::r3_m1_a_reserve_that_cannot_grow_keeps_what_it_held` |
| M2 | Writer registry; SIGTERM then SIGKILL after the wait; named in the alert; unregistered holder refused at once | `flow_it::r3_m2_an_idle_or_hung_writer_outside_launchd_is_stopped_within_a_bounded_time`, `flow_it::r2_h3_a_writer_started_by_any_path_keeps_the_restore_from_starting` (now the unregistered holder) |
| L1 | Registry enforced at runtime; tests by real ledgers | `schemas::tests::every_registered_schema_migrates_to_exactly_its_versions`, `schemas::tests::the_production_stores_migrate_their_registered_schema`, `migrate::tests::r3_l1_the_registry_refuses_an_unregistered_or_different_schema` |
| L2 | Cross-version recovery with the real target binary as its own process; whole-reserve check per device | `generations_it::r3_l2_the_real_target_completes_an_interrupted_install_and_rolls_back`, the M1 tests |
