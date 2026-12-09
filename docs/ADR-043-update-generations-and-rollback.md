# ADR-043 — Update generations, database snapshots and rollback

**Withdrawn 2026-12-07 (ADR-052, sixth round).** The generations, the check
window, the database snapshots, `nucleus generations`, `nucleus rollback`,
the restore gate and the authorization epoch were removed. `tools/build.sh`
now copies the databases a build changes into `memory/backups/` and prints
the commands to go back when a check after the install fails; nothing rolls
back automatically. The text below describes the removed design.

**2026-12-05 update.** ADR-040 was withdrawn. References below to tool
approval requests, delete escalations, reminder-command authorization, and
the session write sandbox describe the earlier implementation. Dashboard
operator authentication uses `[operator_auth]` and `nucleus operator-auth`.
2026-12-09 (ADR-052, ninth round): the dashboard's operator authentication
was removed; `[operator_auth]` is retired and `nucleus operator-auth` is gone.


Date: 2026-11-11
Status: accepted, revised 2026-12-05 (ADR-052). Nucleus never rolls back by
itself: a failed check sends the operator a notice that recommends a rollback
or a fix, and rollback runs only from the operator's terminal after a typed
confirmation. The first install over an older supervisor protocol runs
without a check window. See the implementation
and upgrade requirements in [ADR-043-implementation-notes.md](ADR-043-implementation-notes.md).

**Relates to:**
- [[ADR-030]] — amended. `tools/build.sh` still signs a copy and installs it
  with `mv` over `target/release/nucleus`, and the path stays fixed. What
  changes: the script keeps the last 3 signed builds as numbered
  generations instead of keeping only the installed file; it snapshots the
  databases whose schema the new build changes before the install; and every
  compatible install starts a check window that reports failures.
  ADR-030's cleanup of `target/release/` stays; the generations are stored
  outside that directory.
- [[ADR-020]] — the versioned migrations (`core/src/migrate.rs`, the
  `schema_migrations` ledger) are how an install knows whether a build
  changes a database schema.
- [[ADR-039]] — the SQLite online backup API and `PRAGMA quick_check` used
  for the backup copies are reused for the pre-install snapshots.
- [[ADR-026]] — the heartbeat's service checks are one of the checks run
  inside the window.
- [[ADR-036]] — snapshot restore invalidates outstanding work confirmations.
- [[ADR-016]] — the services that run the binary are the launchd jobs of
  the agent registry; they restart after an install and after a rollback.

## Context

The chores, the Discord bot and the dashboard run the one Rust `nucleus`
binary that ADR-030 consolidated. The WhatsApp bot does not: it is
TypeScript, started through npm (`tools/launchd/whatsapp.plist.example`
runs `npm start`, which `messaging/whatsapp/package.json` defines as
`tsx src/index.ts`), and it is deployed separately from the binary.
`tools/build.sh` builds with the `install-build` profile, signs a copy and
moves it over `target/release/nucleus`. Nothing keeps the build that was
installed before. A bad build therefore stops every chore until a fix is
built and installed. The path cannot change between builds, because the
Full Disk Access grant is tied to it.

The monthly feature radar of October 2026 reported that an upstream
assistant stack keeps sealed install generations, and a second surveyed
product does the same. That product also states the limit that applies to
any rollback with a database: a database that has run a release does not go
back without a snapshot taken before that release.

## Decision

### 1. Generations

Generations cover the Rust `nucleus` binary of ADR-030 and the processes
that run it. The WhatsApp bot is outside them: an install or a rollback of
a generation does not change the bot's code, and a restore of §2 does not
restore the database the bot owns (`memory/whatsapp.db`). Rollback of the
bot is the operator reverting its source and restarting its job, as
before. `memory/whatsapp.db` is never snapshotted or restored (footnote 3).

- `tools/build.sh` keeps the last 3 signed builds as numbered generations.
  A generation is the signed, verified binary plus a record of its version
  (`nucleus --version`), the build time and the migration versions it
  contains.
- Generations live outside `target/release/`, so ADR-030's cleanup of that
  directory does not remove them.
- Install is a move of one generation into the fixed path: the script
  copies the generation to a temporary file in `target/release/` and moves
  that file over `target/release/nucleus`. The installed file is never
  changed in place (ADR-030).
- Rollback is the same move with the previous generation.
- After an install or a rollback, the jobs that run the binary are
  restarted (launchd on the Mac, the systemd user units on Linux, ADR-047). Running processes of the old file keep the file they have open
  until then.
- When a fourth generation is added, the oldest one is removed, together
  with its database snapshots.

### 2. Database snapshots before a schema change

- Before an install, the script compares the migration list of the new
  build with the `schema_migrations` ledger of each database. A build
  changes a database schema when its migration list holds a version that
  the database's ledger does not.
- When a build changes one or more schemas, those databases are copied
  before the install with SQLite's online backup API, and each copy must
  pass `PRAGMA quick_check` (the method of ADR-039). The snapshots are
  stored with the generation that was installed before.
- A failed snapshot stops the install. The installed binary stays
  unchanged.
- A build that changes no schema takes no snapshot.

### 3. The check window

After every install a check window starts. Its length is a `nucleus.toml`
setting; the default is **30 minutes**.

**Who runs the window.** The install step starts a separate job, the
window supervisor, from the previous (known-good) generation, not from the
candidate that was just installed. The supervisor owns the window's timer
and check state, runs the checks against the candidate, and performs the
restore. A candidate that cannot start, or that stops every chore, cannot
stop its own rollback, because no part of the rollback runs from the
candidate's code. The supervisor reads the operator's "keep it" and "roll
back now" answers and the install of a fix (point 2 below) from the
window's state, which it owns. The operator chose a window over an
immediate rollback because a failure can be a small problem that a quick
fix solves, and an immediate rollback would discard the whole version for
it.

Checks run inside the window:

- `nucleus --version`;
- a self-test of the installed binary;
- the heartbeat's service checks (ADR-026).

Behavior (revised 2026-12-05):

1. The first failed round sends one alert naming the failures and giving
   the exact command to roll back. The operator can fix the issues or
   request a rollback. Check failures never initiate a rollback.
2. A fix starts a new window and keeps the known-good rollback target,
   including when the preceding window closed with failed checks.
3. The final round records whether the candidate passed. A failed window
   closes with the candidate still installed and retains the rollback chain.
4. The operator can close an open window with `nucleus generations keep`,
   or request a rollback with `nucleus rollback`. Recovery of an interrupted
   install or rollback still follows `txn.json`.

### 4. Authorization after a restore

A restore of database snapshots (§5) starts a new
authorization epoch:

- A restore starts a new authorization epoch in `memory/authorization-epoch.json`.
  Work confirmations from the earlier epoch expire.
- Actions completed outside Nucleus between the snapshot and the restore
  (a sent email, a push, a delete, a WhatsApp message, a calendar invite)
  are not undone by the restore. Before queued work resumes, Nucleus
  reconciles it against those actions: a queued item whose action already
  happened is marked done, not run again.
### 5. Rollback after the window

`nucleus rollback` restores the target of an open or failed check window,
or the previous generation after a successful window. Run it from the
operator's own terminal. Bot sessions, skill-fires, and other Nucleus
sessions are refused, including if they pass `--yes`.

- When the current build changed no schema, it restores the binary only.
- When the current build changed schema, it prints the affected databases
  and the writes the selected snapshots will replace before restoring them.
- Type `rollback` at the terminal prompt to proceed. An explicit `--yes`
  confirms without a prompt from the operator's terminal.

### 6. Configuration

- `nucleus.toml` `[generations]`: the check window length (default 30
  minutes), the generations directory, the chain limit, the check
  commands, the alert channels.
- The number of generations kept is 3.

## Consequences

- A bad build of the Rust binary stops the chores for at most the check
  window, or until the operator answers "roll back now". This holds because
  the window supervisor runs from the previous generation (§3); it does
  not hold when the previous generation cannot start either.
- A WhatsApp bot change is not covered: a bad bot change is rolled back by
  reverting its source, outside the generations.
- After a restore of snapshots, every approval and confirmation that was
  outstanding must be given again (§4).
- A rollback after a schema change loses the writes made since
  the snapshot. The alert names them, so the operator knows what to redo.
- Disk use grows by up to two more binaries and the snapshots of the
  databases that the last builds changed.
- A rollback restores only the databases whose schema the failed build
  changed. Databases it did not change keep their writes.
- The window adds a waiting period after every install during which the
  checks run and an alert can arrive.

## Rejected alternatives

- **Immediate rollback on the first failed check.** Rejected by the
  operator: the failure can be a small problem that a fix inside the
  window solves, and an immediate rollback discards the whole version for
  it.
- **Rollback of the binary alone after a schema change.** A database that
  has run the new release does not go back; the old binary would run
  against a schema it does not know. The snapshot before the install is
  required.
- **A different install path per generation.** The Full Disk Access grant is
  tied to the fixed path (ADR-030), so every generation is installed at
  that path.

## Decisions taken at build time (former open questions)

1. The generations directory is `[generations] dir`, default
   `<root>/generations/`, compared as a physical path with `<root>/target`
   so ADR-030's cleanup and `cargo clean` do not reach it.
2. The self-test (`nucleus self-test`) loads the settings, checks the
   schema registry, checks that no database's ledger is ahead of the
   build, and rehearses pending migrations on a copy. It writes no
   operator database and sends nothing.
3. `memory/whatsapp.db` is outside the generations: it is never
   snapshotted or restored, and a bot change is rolled back by reverting
   its source.
4. The list of lost writes is per database and per table: rows added,
   changed and removed since the snapshot, and values in columns the
   snapshot does not have.
5. "Keep it" and "roll back now" are `nucleus generations keep` and
   `nucleus generations rollback-now` in a terminal; on WhatsApp the DM
   chat session can run them (there is no interpreter path of their own).
   The authorization epoch advances when restoring database snapshots.
6. A fix inside the window supersedes the window; a manual rollback after
   the fix's window restores the generation installed before the first
   install of the chain, with, per database, the snapshot taken before the
   first install that changed it. An install that would chain more than
   `chain_max_generations` (default 4) is refused.
7. Origin: the October 2026 feature radar; the operator's reason for the
   window is quoted in §3.

## Verification

- **Generations:** three consecutive builds leave three numbered
  generations; a fourth removes the oldest and its snapshots;
  `target/release/` holds only the installed binary after each install.
- **Install path:** after install and after rollback, `codesign --verify
  --strict` passes on `target/release/nucleus`, the file was replaced by a
  rename (new inode), and a vault read from a launchd job succeeds (the Full
  Disk Access grant still applies).
- **Schema detection:** a test build with one added migration for one
  database snapshots that database only; a build with no added migration
  takes no snapshot.
- **Snapshot failure:** a snapshot that fails `quick_check` stops the
  install and leaves the installed binary unchanged.
- **Window checks:** a failed self-test sends one alert that names the
  check and gives the rollback command. The failed build and its database
  writes remain in place at the end of the window.
- **Fix inside the window:** a failing build followed by a passing build
  inside the window does not roll back.
- **Operator answers:** "keep it" closes the window; "roll back now"
  rolls back before the window ends.
- **Rollback after the window:** `nucleus rollback` without a schema change
  restores the binary only. With a schema change it shows the writes that
  would be lost. Both paths require confirmation from the operator's terminal.
- **Supervisor:** a candidate that exits at once or hangs stays installed
  and prompts one notice from the previous generation's supervisor.
- **Authorization epoch:** a snapshot taken while an approval grant is
  unconsumed, the grant consumed after the snapshot, then a restore: the
  grant is refused after the restore, and so is every grant and
  confirmation outstanding at the restore. A queued item whose action was
  completed between the snapshot and the restore is not run again.
- **Setting:** a changed window length in `nucleus.toml` moves the final
  check round.
