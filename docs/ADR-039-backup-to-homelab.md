# ADR-039 — Daily encrypted backup to the homelab

**Status:** Accepted (2026-11-03) — Implemented (2026-11-03). The off-site
amendment (2026-11-11) and the backup on the homelab as control plane
(ADR-047) are implemented (2026-11-12); not installed.

**Builds on:**
- [[ADR-016]] — the agent registry; the backup is a `maintenance` agent.
- [[ADR-020]] — DB ownership; launchd templates and the install script.
- [[ADR-026]] — the heartbeat, which detects a backup that stopped running.
- [[ADR-029]] — chore state; the backup's watermarks.
- [[ADR-035]] — vault-check, whose schedule gate this job copies.

## Context

Everything Nucleus needs to be rebuilt existed only on the Mac: the SQLite
databases in `memory/` (among them `session_index.db`, the only remaining
text of deleted transcripts), the private skills tree, `.env`, the WhatsApp
pairing state, the Claude Code transcripts and Tier-2 memory, and the
Obsidian vault. The repository holds the code, not this state. A lost or
broken disk meant losing all of it.

The operator has a homelab on the same network with an HDD for bulk data.
The homelab already backs itself up with restic to a repository on that HDD.

## Decision

A `nucleus backup` command and a `backup` launchd job. restic runs on the
Mac and writes to an `sftp:` repository on the homelab's HDD. The data is
encrypted on the Mac; the homelab stores only ciphertext.

### What is backed up

`[backup] paths` in `nucleus.toml` (the default list is in
`nucleus.toml.example`). Entries are workspace-relative, `~/`-relative, or
one of the placeholders `{claude_project}` (this workspace's directory under
`~/.claude/projects/`), `{vault}` (`[obsidian] vault_path`) and
`{launchd_prefix}`. A wildcard is allowed in the last component only. The
default list:

- workspace: `memory/`, `.nucleus/`, `.env`, `nucleus.toml`,
  `.claude/settings.local.json`,
  `messaging/whatsapp/auth/`, the gitignored planning docs, the rendered
  cloudflared yaml;
- Claude Code: the project directory (transcripts and Tier-2 memory),
  `settings.json`, `CLAUDE.md`, `skills/`, `output-styles/`, `hooks/` and the
  status line script that `settings.json` refers to;
- the Playwright storage-state snapshot (ADR-022), the cloudflared directory,
  the commit-guard directory (`~/.config/commit-guard/`: denylist, scanner,
  hook dispatcher) and the global git hooks (`~/.config/git/hooks/`), the
  installed Nucleus launchd plists;
- the Obsidian vault.

Not backed up: tracked source (it is in git), `target/`, `node_modules/`,
caches, the Playwright browser profile, the Caddy certificate store (Caddy
requests new certificates). `[backup] exclude` holds file and directory names
excluded at any depth. A configured path that does not exist is skipped and
logged.

### SQLite

Every file under the backed-up paths that starts with SQLite's 16-byte
header is a database, whatever its name (this catches `*.db.bak-*` copies).
Each one is copied with SQLite's online backup API (rusqlite 0.32, which links
the same `libsqlite3-sys` as sqlx) in a single step, which is one read
transaction, so the copy is consistent while the bots write. The copy is
switched to `journal_mode=DELETE` and must pass `PRAGMA quick_check`. Copies
go to `<staging_dir>/work/sqlite/<absolute path>` (the same layout as the
homelab's own backup), and the live file with its `-wal`, `-shm` and
`-journal` files is excluded from restic. `work` is the only directory the
job creates or deletes: it holds a marker file, and a `work` without the
marker is never removed. A `staging_dir` that is `/`, the home directory or
one of its parents, or that contains or lies inside a backed-up path is a
configuration error. Snapshots made on the first day used
`<staging_dir>/sqlite`; restore handles both layouts. restic expands
environment variables in exclude files, so every `$` in an exclude line is
written as `$$`. A database whose copy fails is also excluded (a raw
copy of a live database is what this step avoids); the run then fails.

The walk that finds the databases and restic's own walk must exclude the
same entries. Exclusions are therefore names only, matched the same way on
both sides.

### The HDD guard

When the HDD is not mounted, its mount point is an empty directory on the
homelab's system disk. `restic backup` refuses a path without an initialised
repository, so a run that starts with the HDD missing fails. The risk is
during a run: if the HDD disappears after restic has opened the repository,
restic's SFTP backend creates missing directories, and data could go to the
system disk. The job runs
`findmnt -n -P -o UUID,SOURCE,TARGET --target <repository path>` and the
same for `/` over SSH before the backup, again after the backup (before
`forget --prune`), and again before `restic check`. It refuses when:

- the path does not exist;
- the path's filesystem is the root filesystem (same UUID, same block device
  without the btrfs subvolume suffix, or mount target `/`);
- the path's filesystem UUID is not `NUCLEUS_BACKUP_HDD_UUID`.

A refusal at any of the three points is a failed run with an alert; after a
refusal nothing more is written to the repository. `nucleus backup guard
[--path <p>]` runs only the guard. The repository string must be the
`sftp:host:/absolute/path` form so the guard knows the absolute path.

Optional manual hardening on the homelab, not done by Nucleus: with the HDD
unmounted, `chattr +i` on the empty mount-point directory makes it
read-only on the system disk, so nothing can create files there while the
HDD is missing. It must be run while the HDD is unmounted.

### Password

A random 256-bit password, stored in two places: the Mac's login Keychain
(restic reads it through `--password-command`, which runs `security
find-generic-password -w`), and a root-only file on the homelab, so the
backup can be read when the Mac is gone (the homelab repository uses the same
model). The password is never in an argument list, log, tracked file or
alert. The operator keeps a third copy outside both machines.

### Schedule, retention, check

launchd wakes `nucleus backup run --scheduled` at :00, :15, :30 and :45.
The run proceeds when `[backup] cron` (05:30 daily) has a match since the
last successful scheduled run, so a Mac that was asleep runs it at the next
wake. Without a watermark the first wake runs. After a backup with no
failure, `restic forget --prune` keeps 7 daily, 4 weekly and 12 monthly snapshots,
grouped by host and tag (the root list changes when a configured path
appears, and grouping by paths would then keep every snapshot). Snapshots
carry a fixed host name and the tag `nucleus`. A run with any failure
(a database copy, an unreadable file) does not prune: an incomplete snapshot
must not push a complete one out of the retention window. When `[backup]
check_cron` (Sunday 05:30) is due and nothing failed, the run ends with
`restic check --read-data-subset 10%`.

A run holds `memory/backup.lock`; a second run at the same time exits.

### Failure handling

A failed scheduled run (guard refusal, SSH failure, SQLite copy failure,
restic error, files restic could not read, forget or check failure) exits
non-zero, which the dashboard's `/agents` shows as an error, and enqueues one
WhatsApp alert to the operator's DM through the outbound queue, keyed by the
cron occurrence, so it is sent once per day. The alert text is code-owned and
holds no paths, host names or command output; details go to
`memory/backup.log`. The run is retried every `retry_minutes` (60) until it
succeeds; the first success after any outstanding alert, from the same day or
an earlier one, sends one short recovery note. restic 0.19 writes the
per-file errors and the `exit_error` message of `backup --json` to stderr;
both streams are parsed and every error is logged. Exit code 3 (snapshot
written, some files not read) is a failure unless every reported error is a
file that disappeared between restic's listing and its read ("no such file
or directory" during scan or archival). A successful run sends nothing.

Configuration: both `.env` values unset means the backup is not set up, and
the scheduled job does nothing. Only one of them set, or an invalid value
(repository form, Keychain names, `staging_dir`, excludes), is a failed run
with an alert.

### A backup that stops running

The alert covers runs that start. A job that is unloaded, a binary that
crashes before it can alert, or a Mac that is off produce no run. Every
successful backup writes the chore-state watermark `backup.last_success`
(RFC 3339). The heartbeat (ADR-026) already checks chore watermarks from its
watchlist note; the backup is one more item there: a `backup.last_success`
older than 30 hours is reported.

### Restore

`nucleus backup restore --to <empty dir> [--snapshot <id>] [--path <entry>]...`
restores into a directory where files land at their absolute paths, then
moves the SQLite copies from the staging layout back to their original paths
under that directory. `--path` takes the same syntax as `[backup] paths` and
includes both the original and the staged path. Without the Mac, on the
homelab: `restic -r <path> --password-file <root-only file> restore latest
--target <dir>`; the SQLite copies are then under
`<dir>/<staging dir>/work/sqlite/<original path>` (`<staging dir>/sqlite/`
for the snapshots of the first day).

### On the homelab (ADR-047)

With the control plane on the homelab, the homelab runs the same job from a
systemd timer (generated from `tools/jobs.toml`, job `backup`, both roles).
`NUCLEUS_BACKUP_REPOSITORY` may then be an absolute local path on the HDD;
the HDD guard runs the same `findmnt` probe locally. Linux has no login
Keychain: `[backup] password_file` names a file only its owner can read,
and restic gets `--password-file`. The Mac keeps a backup of what only it
holds (its sessions, browser logins and configuration) to its own
repository on the homelab over SFTP, with its own `snapshot_host`
(`tools/deploy/nucleus.mac.toml.example`). Details in the implementation
notes.

### Configuration split

- `.env`: `NUCLEUS_BACKUP_REPOSITORY`, `NUCLEUS_BACKUP_HDD_UUID` (both
  identify one operator's setup). Unset: the scheduled job does nothing.
- `nucleus.toml` `[backup]`: schedule, check schedule and subset, retention,
  paths, excludes, Keychain item names, staging directory, snapshot host
  name, retry interval, SSH timeout, restic binary, alert switch and alert
  channels, the password file (Linux), the off-site status file.

## Consequences

- First backup about 1.2 GB; daily runs add what changed. `usage.db` is
  rewritten by each SQLite copy, but restic's content-defined chunking stores
  only the changed pages.
- The staging directory needs free space equal to the databases (~460 MB)
  during a run; it is removed at the end.
- restic reads `~/Documents`, which macOS protects. It runs as a child of the
  signed `nucleus` binary, which holds the Full Disk Access grant (ADR-030).
- The homelab's HDD holds both the homelab's repository and this one. A
  failure of that disk loses the backups, not the Mac's data. A second,
  off-site copy is not part of this decision; the amendment below adds it.

## Rejected

- **Time Machine to the homelab.** Copies live SQLite files as files, has
  no HDD guard, and does not cover the homelab-side restore without the Mac.
- **The homelab pulling from the Mac.** Needs SSH access into the Mac and
  moves the password away from where the data is encrypted.
- **`sqlite3 .backup` as a subprocess.** Works, but the in-process API with
  `quick_check` gives one error path per database and no shell quoting of
  database paths.
- **`--files-from` with a full file list.** restic records every listed path
  as a snapshot path, so snapshots would never share a parent and retention
  groups would grow without limit.
- **A separate dead-man's switch** (an external monitor pinged on success).
  The heartbeat already reads chore watermarks; a second mechanism would
  duplicate it.

## Amendment: off-site copy (2026-11-11)

**Status:** accepted (2026-11-11); implemented 2026-11-12, not installed
(the operator sets it up on the homelab). See
[ADR-039-implementation-notes.md](ADR-039-implementation-notes.md).

**Relates to:** [[ADR-045]] (the storage key was first kept in the secret
store and read through the broker's value verb; since ADR-052's fifth
round it is a systemd credential, decision 4), [[ADR-046]] (a
failed or overdue off-site copy is listed in the "what needs you" view),
[[ADR-047]] (the control plane moves to the homelab).

2026-12-09: the "what needs you" view named above was removed in ADR-052's
eighth round. A failed or overdue off-site copy now reaches the operator
once, as an alert on each channel in `[backup] alert_channels`
(`whatsapp-dm`, the default, and `ntfy`); with `[backup] notify = false`
no alert is sent. Either way the open item is recorded in
`memory/backup_offsite.db`, and `nucleus backup offsite report` prints it.
The WhatsApp alert in the note under decision 7 below is the default
channel.

2026-12-09 (correction): the note above promises more than the code
does. As read in `chores/backup/src/lib.rs` (`notify`, `Alerts`),
`chores/backup/src/offsite.rs` (`report`) and `core/src/backup_offsite.rs`
(`observe`): with `notify = true` and an empty `alert_channels`, no alert
is sent and nothing is logged about it; the item is still recorded.
`whatsapp-dm` without an operator direct-message target (the first entry
of `WHATSAPP_ALLOWED_DM_JIDS` empty or unset) sends nothing on that
channel and logs a warning; the other listed channels still run, and the
run's own result does not change. The report runs on every wake of the
scheduled backup job when `[backup] offsite_status` is set (and on
`nucleus backup offsite report`), and each time it lists the alert of
every item that is still open. A failed item's key holds its count of
failed runs, so each further failed run gives a new alert. The open
failed item keeps only one message and one count: a further failed run
replaces the stored message with its own and adds one to the count
(`observe`, the update of the open failed item), and the report lists
that item once, with the current message under a key that holds the
current count. `notify` (`chores/backup/src/lib.rs`) returns before
trying any channel when `[backup] notify` is false, and with no channel
set it has none to try; either way it sends nothing and records nothing
as sent. An alert is therefore sent only when `[backup] notify` is true
and at least one channel is set; setting a channel alone sends nothing.
Once both hold (the settings are read again on each run of the command),
the next wake sends one message for the open failed item: the stored
message of its latest failed run, unchanged, normally once per key on
each channel (on WhatsApp once the queue has accepted it, on ntfy once
it was published), and each further failed run then sends its own
latest message under its new key. The count of failed runs goes into
the key only (`backup-offsite:failed:<id>:<count>`, built in `observe`
in `core/src/backup_offsite.rs`); it is not part of the message text
(`failed_alert` in the same file). The reason of an earlier failed run
of that item is not sent. An alert that a listed channel did not deliver
(for example `whatsapp-dm` without a target) is tried again the same way
on a later wake while its item stays open. On ntfy the
"once" rests on a watermark per key in `machine_state.db`
(`notify_ntfy`: the watermark is read before the publish and written
after it): when the publish succeeds but writing the watermark fails, or
two reports run at the same time and both read the watermark before
either writes it, the same notice is published twice. Once the item is
closed, its alert is no longer listed; the recovery message is listed
only on the wake that closes the item, and is not tried again if it did
not go out then.

### Context

A check on 2026-11-11 found that both restic repositories, the homelab's
own and this one (712 MiB), are on the same HDD as the media library.
Losing that disk loses both backups. The Consequences section above records
that limit and leaves the off-site copy out of the original decision. The
limit matters more with the control plane on the homelab (ADR-047),
because the homelab then holds the live data as well.

A mirror of the backup disk was considered first. The operator will not add
a second disk soon, so the off-site copy is the only second copy of the
repositories.

### Decision

1. **One off-site copy, no mirror disk.** Every restic repository on the
   homelab's backup disk (the homelab's own repository and this ADR's
   repository) is copied to one private bucket at an off-site object storage
   provider, within that provider's free tier (10 GB). This is the only
   second copy: after a failure of the homelab's backup disk, a restore
   downloads from the bucket.
2. **`restic copy`, nightly, on the homelab.** `nucleus backup offsite run`
   runs from a systemd timer on the homelab. For each repository listed in
   its configuration file it runs `restic copy` into its own repository
   under the bucket (a path prefix per source repository), creating it the
   first time with the source's chunker parameters. The sources are read
   without a lock (`--no-lock`), so the job never writes into a source
   repository and cannot block the backup that writes it; the timer runs
   outside the ADR-039 backup's window. After a successful copy the
   off-site repository applies its own age-based retention (`forget
   --keep-daily/weekly/monthly --prune`, by default the ADR-039 policy
   above) and does not grow without limit. It never mirrors what a source
   still holds: the off-site copy must survive a source that was lost,
   replaced or damaged.

   **A changed source stops the run.** The job records each source's
   repository id and snapshot list at every run. A source that was
   re-initialised or replaced (another id), lists no snapshot, has an
   unreadable snapshot file, a snapshot dated in the future, or lost its
   newest recorded snapshot or more than half of the recorded ones, stops
   the run before anything is uploaded or pruned, with a failed run and an
   alert, until the operator checks it and accepts it.
3. **Encrypted before upload.** restic encrypts the data before it leaves
   the homelab, so the provider stores only ciphertext. Each off-site
   repository uses the password of its source repository.
4. **The provider's application key is a root-only file on the homelab,
   given to the job as a systemd credential** (revised 2026-12-07, ADR-052
   fifth round; it was first kept in the secret store and read through the
   ADR-045 broker, which was removed). The file
   (`/etc/nucleus-backup/offsite-key.toml`, root, 0600) holds `key_id` and
   `application_key`; the unit's `LoadCredential=backup-offsite-key:<file>`
   gives the job a copy under `$CREDENTIALS_DIRECTORY` that only the job's
   user can read. The job is a root-owned executable running as root or a
   dedicated OS user, never the workspace user. It reads the key at the
   start of each run, refuses a file that a user other than root and the
   job's user could change or that group or others could read, passes the
   key only in the environment of the restic processes that reach the
   bucket (and signs its own usage requests with it), and fails closed when
   the file is missing, unprotected or invalid: no upload happens without
   the key. The key is not in `.env` or a tracked file.
5. **The restic passwords do not move.** They stay where the Password
   section above keeps them (for this repository: the Mac's login Keychain,
   a root-only file on the homelab, the operator's copy outside both
   machines; the homelab's own repository keeps its root-only file). They
   are recovery material: a restore may be needed when the secret store is
   unavailable, so they do not depend on it. The job
   names the password files in its configuration; restic reads them.
6. **Size limit.** Before uploading, the job reads what the bucket holds
   from the provider's API with the same key (every version of every
   object, so unused restic data and hidden versions count, and the parts of
   unfinished uploads) and adds an upper bound of the run's upload (the
   source data of the snapshots to copy). Above the configured limit
   (default 9 GB, below the 10 GB free tier) it uploads nothing and the run
   fails. Above the warning level (default 80 % of the limit) it uploads and
   raises a warning, so the operator acts before the limit is reached. A
   prune repacks at most what stays under the limit. The bucket's lifecycle
   keeps only the latest version of each object.
7. **Failures reach the operator twice.** The job runs as the consumer
   user and does not write the workspace's stores. It writes a code-owned
   status file (failure kinds, counts, sizes; no paths, names or command
   output). The workspace side reads it each time the ADR-039 scheduled job
   wakes (locally, or over the same SSH connection the HDD guard uses) and
   turns a failed run, a size warning, or no run for 30 hours into a "what
   needs you" item (ADR-046) and a WhatsApp alert through the ADR-039 alert
   path (once per failed run, once per warning or overdue period; a
   recovery note after a failure).
   2026-12-08 (ADR-052, eighth round): the "what needs you" view (the
   Blocked list) was removed. The open items stay in
   `memory/backup_offsite.db` and `nucleus backup offsite report` prints
   them; the operator sees a problem through its WhatsApp alert, once.
8. **Configuration.** The job reads a configuration file owned by root (or
   by the consumer user) that no other user can write: the bucket's
   repository URL, the source repositories and their password files, the
   key file when it is not the systemd credential, the size limit. The workspace's
   `nucleus.toml` and `.env` do not configure the upload, so the workspace
   user cannot redirect it.

### Consequences

- The internal backups survive the loss of the homelab's backup disk and of
  the homelab itself.
- With no mirror, a failure of the backup disk leaves one copy, at the
  provider, until the disk is replaced and the next nightly runs fill it.
  The restore after such a failure downloads from the bucket.
- The off-site copy must stay within the free tier's 10 GB; the job stops
  uploading at the configured limit rather than exceed it.
- A homelab restart does not stop the off-site upload: the key file is
  read at each run. A missing or unprotected key file fails the run with
  its own item and alert.
- A restore from the bucket needs only the restic password and a key with
  read access to the bucket.

### Rejected alternatives

- **The key in `.env`.** Rejected by the operator: the key goes into the
  operational secret store account.
- **A mirror of the backup disk.** The operator will not add a second disk
  soon (2026-11-11). It would protect against the disk's failure only, not
  against the loss of the homelab.
- **A sync of the repository directories** (an object-storage sync tool).
  It copies whatever is on the disk, including a half-written or damaged
  repository, and its deletes follow the source; `restic copy` reads the
  source through restic and writes only complete snapshots.
- **The upload configured from the workspace.** A session of the workspace
  user could point the job at another bucket or another password file.

### Open questions / footnotes

1. Which repositories go off-site when the two together pass the limit.
   Until the operator decides, the run fails and uploads nothing.
2. Restore drill frequency from the bucket (manual, see the implementation
   notes).

### Verification

- After an upload, the off-site objects hold no plaintext (a search for a
  known file's content in the uploaded objects finds nothing).
- A restore from the off-site copy to an empty directory on another machine
  succeeds with the restic password.
- The application key is absent from `.env`, from tracked files and from
  logs; a missing or unprotected key file makes the upload fail with an
  item and an alert, and nothing is uploaded.
- A source repository that is re-initialised, emptied or damaged makes the
  run fail without a change to the bucket, and the off-site snapshots stay.
- A bucket whose stored bytes plus the upload pass the limit makes the run fail
  without an upload; one above the warning level uploads and warns.
- A snapshot forgotten in the source repository stays off-site until the
  off-site retention's own policy drops it by age.
- The off-site usage reported by the provider stays under 10 GB.
