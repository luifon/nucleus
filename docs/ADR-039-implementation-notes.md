# ADR-039 implementation notes — off-site copy (amendment of 2026-11-11)

The original ADR-039 job (`nucleus backup run`) is unchanged. These notes
cover the off-site copy that the amendment adds: one private bucket at an
S3-compatible object storage provider, no mirror disk.

## Pieces

| Piece | Where |
|---|---|
| The homelab job (`nucleus backup offsite run`) | `chores/backup/src/offsite.rs` |
| The status file format, the workspace store, the alert texts | `core/src/backup_offsite.rs` (`memory/backup_offsite.db`, registered in `nucleus/src/schemas.rs`) |
| The ADR-046 source and line | `core/src/needs_you/sources.rs` (`OffsiteBackup`), `core/src/needs_you/mod.rs` (`Kind::Backup`, `Pending::OffsiteBackup`) |
| The workspace report (`nucleus backup offsite report`, and every wake of `nucleus backup run --scheduled`) | `chores/backup/src/offsite.rs` (`report`), `chores/backup/src/lib.rs` |
| systemd units and the job's configuration template | `tools/systemd/nucleus-backup-offsite.{service,timer}.example`, `tools/systemd/backup-offsite.toml.example` |
| Tests | `chores/backup/src/offsite/tests.rs`, `core/src/backup_offsite.rs` (tests module), `core/src/needs_you/mod.rs` (fixtures) |

## Two processes, two users

The copy needs the bucket key, which only a registered consumer of the
broker's value verb may receive (ADR-045 §3): a root-owned executable
running as the reference's `consumer_uid`, never the workspace user. That
process therefore cannot write the workspace's databases or its outbound
queue. The split follows `broker::alert`:

1. **The job** (`offsite run`, consumer user, systemd timer on the homelab)
   copies and writes `status.json` in its state directory
   (`/var/lib/nucleus-backup-offsite`, systemd `StateDirectory`, mode 0755,
   file 0644). The file holds only code-owned fields: failure kinds, counts,
   the size check, times. Repository names, paths, host names and restic's
   output go only to the journal.
2. **The report** (workspace user) reads that file and applies it to
   `memory/backup_offsite.db`, then queues the alerts through the ADR-039
   path (`notify`: `[backup] notify`, the operator's DM from
   `WHATSAPP_ALLOWED_DM_JIDS`, `enqueue_whatsapp_once`). It runs on every
   wake of the scheduled ADR-039 job (every 15 minutes on the Mac) when
   `[backup] offsite_status` is set, before that job's own gate, and a
   failure of the report is logged and never stops the backup.
   `offsite_status = "ssh:/var/lib/nucleus-backup-offsite/status.json"`
   reads the file over SSH on the host of `NUCLEUS_BACKUP_REPOSITORY` (the
   connection the HDD guard already uses); an absolute path reads it
   locally (after ADR-047 stage 3, when the workspace is on the homelab).

## The job, step by step

1. **Configuration.** `--config` (default `/etc/nucleus-backup/offsite.toml`)
   must pass `broker::allowlist::check_protected_path` with root and the
   job's own uid as trusted owners: not a link, not writable by group or
   others, and the same for every directory above it. The workspace's
   `nucleus.toml` and `.env` are never read by this subcommand (it is
   handled before `Settings::load`), so a session of the workspace user
   cannot point the upload at another bucket or another password file. A
   configuration error is a failed run with a status (`config`).
2. **Lock.** `run.lock` in the state directory; a second run exits non-zero
   and writes no status (the running one writes its own).
3. **Sources and size.** Each `[[repository]] path` must hold a restic
   `config` file (an unmounted disk leaves an empty mount point). The size is
   the bytes of the files under each source directory, links not followed.
   This is an upper bound of what the off-site copy holds after retention
   and prune (the off-site repository holds the same snapshots, repacked; a
   prune leaves at most `prune_max_unused` of unused data). A missing source
   or a total above `limit_bytes` (default 9 000 000 000) stops the run before
   the key is requested; a total at or above `warn_percent` (default 80) of
   the limit is reported in the status and the run continues.
4. **Key.** Two value references (`key_id_reference`, default
   `backup-offsite-key-id`; `key_reference`, default `backup-offsite-key`),
   each requested with `broker::client::broker_uid` +
   `request_to_broker` (the socket must belong to the broker's own user, and
   the peer must run as it). A refusal code maps to a fixed
   `KeyRefusal` (`locked`, `store_unreachable`, `missing`, `not_allowed`,
   `broker_unreachable`, `other`); the run stops and nothing is uploaded.
   There is no fallback source. The broker counts the refused request as
   waiting, as for any consumer.
5. **Per repository.** restic runs with a cleared environment: `PATH` from
   `path_env`, `HOME` the state directory, `AWS_ACCESS_KEY_ID` and
   `AWS_SECRET_ACCESS_KEY` from the broker, `--password-file` the source's
   password file, `--cache-dir <state>/cache`, `--retry-lock 10m`, and
   `s3.region` when configured. The key is never in an argument list, a file
   or a log line.
   - `cat config` on `<destination>/<name>`: exit 0 opens it, exit 10 (no
     repository, restic ≥ 0.17) creates it with `init --from-repo <source>
     --copy-chunker-params` (same password as the source, so the copy
     deduplicates like the source), anything else is an `init` failure.
   - `copy --from-repo <source> --from-password-file <file>`: copies only
     snapshots the off-site repository does not have.
   - Retention: `snapshots --json` of both; the off-site snapshots whose
     `original` (or id) is not among the source's snapshots are forgotten
     with `forget --prune --max-unused <prune_max_unused>`. A source that
     lists no snapshot never empties the off-site copy.
6. **Status.** Written atomically (temporary file, rename). The process
   exits non-zero when the run failed, so `systemctl status` shows it.

## Workspace store and alerts

`memory/backup_offsite.db`:

- `offsite_runs (run_id, finished_at, ok, observed_at)`: each run once.
- `offsite_items (id, kind, opened_at, runs, percent, alert_text,
  closed_at)`: at most one open row per kind (`failed`, `size`,
  `overdue`), enforced by a partial unique index.

`observe` (one transaction):

| Event | Item | Alert (source key, sent once) |
|---|---|---|
| A new failed run | opens `failed` or adds one to its `runs` | `backup-offsite:failed:<id>:<runs>`: one per failed run |
| A new good run with an open `failed` | closes it | `backup-offsite:failed:<id>:recovered` |
| A run at or above the warning level (or over the limit) | opens `size` or updates its percent | `backup-offsite:size:<id>`: one per warning period |
| A run below the warning level | closes `size` | — |
| No run finished within `[backup] offsite_overdue_hours` (30) of now, after at least one run was seen | opens `overdue` | `backup-offsite:overdue:<id>` |
| Any new run | closes `overdue` | — |

The alerts of open items are recomputed on every report and deduplicated by
the outbound queue's `source`, so a queue that could not be opened on one
wake catches up on the next. Every alert text is code (`core/src/backup_offsite.rs`);
only counts, sizes and times come from the status file, and the status
parser refuses unknown fields, unknown failure kinds and other versions.

The ADR-046 line (`backup #<id> · … → …`) is code-written per problem; the
route is `/needs-you?backup=<id>` (no page of its own). The dashboard's kind
list (`web/src/lib/needsYou.ts`) has the new `backup` kind; the generated
`NeedsYouKind.ts` was regenerated with `npm run generate:api`.

## Setup (operator, on the homelab; nothing here is installed by Nucleus)

1. Create the bucket (private) and an application key limited to it. Store
   the key id and the application key in one item of the homelab's
   operational account, shared to the homelab's collection (ADR-045 §2).
2. Add to the broker allowlist (`/etc/nucleus-broker/allowlist.toml`):

   ```toml
   [[value]]
   reference = "backup-offsite-key-id"
   item = "<item id>"
   field = "username"
   consumer_uid = 0                    # or the dedicated consumer user
   consumers = ["/usr/local/libexec/nucleus/nucleus"]

   [[value]]
   reference = "backup-offsite-key"
   item = "<item id>"
   field = "password"
   consumer_uid = 0
   consumers = ["/usr/local/libexec/nucleus/nucleus"]
   ```

   With `consumer_uid = 0` the job runs as root, which can read the
   root-only password files. A dedicated user needs read access to the
   password files and the repositories, membership of the broker's client
   group, and `consumer_uid` set to its uid. Either way the consumer is
   never the workspace user or the operator (the allowlist refuses both).
3. Fill `tools/systemd/backup-offsite.toml.example` and install it as
   `/etc/nucleus-backup/offsite.toml` (root, 0600); render and enable the
   service and timer (header of the service template).
4. On the machine with the WhatsApp bot (the Mac before ADR-047 stage 3),
   set `[backup] offsite_status = "ssh:/var/lib/nucleus-backup-offsite/status.json"`.
   After stage 3, the plain path.
5. Run once by hand: `systemctl start nucleus-backup-offsite.service`, then
   `nucleus backup offsite status` and `nucleus backup offsite report` on the
   workspace side.

## Restore from the bucket (after a failure of the backup disk)

On any machine with restic, with a key that can read the bucket and the
repository's password (from the operator's copy outside both machines):

```sh
export AWS_ACCESS_KEY_ID=… AWS_SECRET_ACCESS_KEY=…     # typed, not stored
restic -r s3:https://<endpoint>/<bucket>/<name> --password-file <file> snapshots
restic -r s3:https://<endpoint>/<bucket>/<name> --password-file <file> restore latest --target <empty dir>
```

The broker is not needed. To refill a replaced backup disk, `restic init
--from-repo <off-site> --copy-chunker-params` a new local repository and
`restic copy` from the bucket into it, or let the next ADR-039 runs start a
new repository.

## Tests

No test contacts a provider or reads a real repository or password.

- `chores/backup/src/offsite/tests.rs` starts an in-process fake S3 endpoint
  (axum on `127.0.0.1`: path-style buckets, PUT with AWS chunked upload
  encoding, ranged GET, HEAD, DELETE, ListObjectsV2 with delimiter and
  continuation, bucket location). It refuses every request whose
  `Authorization` header does not carry the test key id, so the key from the
  (fake) broker is proven to reach restic. Temporary restic repositories with
  synthetic passwords and a marker file are the sources.
  - `copies_each_repository_encrypted_restores_and_keeps_the_source_retention`:
    two repositories copied under their names; no uploaded object holds the
    marker or the key; no file of the state directory holds the key; a
    restore from the off-site copy with only the restic password returns the
    file; a second run is a no-op; a snapshot forgotten in the source is
    forgotten off-site after the next run; the status file carries no names
    or paths and round-trips through the workspace parser.
  - `a_locked_broker_or_a_missing_key_uploads_nothing`: locked, missing and
    unreachable broker: the run fails with that reason and the fake endpoint
    receives no request.
  - `the_size_limit_stops_the_upload_and_the_warning_level_reports`: over the
    limit, the key is not requested; at the warning level the run continues;
    a missing source stops it; links are not followed when measuring.
  - Configuration validation, the protected-file check, the broker client
    failing closed without a broker (and on a socket owned by the calling
    user), the retention choice, the status locations, and the report turning
    a status into one item, one alert, the ADR-046 line and a recovery note.
- `core/src/backup_offsite.rs` tests: one alert per failed run, recovery,
  the size warning period, overdue before and after a run, the status
  parser's refusals.
- The restic integration tests are skipped (with a message) when `restic`
  is not installed. They ran here with restic 0.19.1.

## Residuals and limits

- The real broker path (`BrokerKeys` against a broker running as its own
  user, with the consumer user) needs the OS users of ADR-045 and is not
  exercised by these tests; the client functions it uses are the ones the
  broker's own tests cover. A first manual run on the homelab is the check.
- The key lives in the job's memory and in the environment of its restic
  processes for the run; root and the consumer user can read
  `/proc/<pid>/environ` of those processes. That is the consumer's
  ADR-045 trust boundary.
- The size measured is the source repositories on disk, not the provider's
  reported usage. The Verification item "the usage reported by the provider
  stays under 10 GB" is a manual check in the provider's console.
- The workspace user can read `status.json` but not write it (the state
  directory belongs to the consumer user). A user that could write it could
  only add or hide code-owned items and alerts; the overdue check still
  fires when no new run arrives.
- On the homelab before ADR-047 stage 3, the locked-broker item of ADR-045
  §4 is raised only where a workspace checks the homelab's broker; the
  off-site failure item (`no storage key: the login broker is locked`) and
  its alert cover the backup's wait.
- The overdue check needs one observed run; a job that never ran once is not
  reported (the first manual run of the setup covers it).
