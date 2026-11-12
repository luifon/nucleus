# ADR-039 implementation notes — off-site copy (amendment of 2026-11-11)

The original ADR-039 job (`nucleus backup run`) is unchanged. These notes
cover the off-site copy that the amendment adds: one private bucket at an
S3-compatible object storage provider, no mirror disk.

## Pieces

| Piece | Where |
|---|---|
| The homelab job (`nucleus backup offsite run`) | `chores/backup/src/offsite.rs`; the bucket usage and SigV4 signing in `chores/backup/src/offsite/s3.rs` |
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
   locally (on the homelab, which runs the control plane under ADR-047).
   Only the control plane reports: on a machine whose
   `NUCLEUS_MACHINE_ROLE` is `node`, `backup offsite report` and
   `backup offsite run` are refused and the scheduled job ignores
   `offsite_status` with a warning, so a configuration copied from the
   control plane does not send each alert twice.

## The job, step by step

1. **Configuration.** `--config` (default `/etc/nucleus-backup/offsite.toml`)
   must pass `broker::allowlist::check_protected_path` with root and the
   job's own uid as trusted owners: not a link, not writable by group or
   others, and the same for every directory above it. The workspace's
   `nucleus.toml` and `.env` are never read by this subcommand (it is
   handled before `Settings::load`), so a session of the workspace user
   cannot point the upload at another bucket or another password file. A
   configuration error is a failed run with a status (`config`).
   `restic_bin` (default `/usr/bin/restic`) must be absolute and pass the
   same check with root as the only owner before anything runs: it receives
   the key, so a user-writable directory on a `PATH` cannot slip another
   binary in (`config` failure otherwise; the key is not requested).
2. **Lock.** `run.lock` in the state directory; a second run exits non-zero
   and writes no status (the running one writes its own). There is no
   `busy` failure kind.
3. **Sources.** Each `[[repository]] path` must hold a restic `config` file
   (an unmounted disk leaves an empty mount point; `source_missing`). Then
   each source is read with `--no-lock --no-cache` and without the key
   (`cat config`, `snapshots --json`) and compared with its record,
   `<state>/repositories/<name>.source.json` (config id, snapshot ids, the
   newest one). The run stops with `source_changed`, before the key is
   requested and with no request to the bucket, when a source:
   - has another config id (re-initialised at the same path, or replaced);
   - lists no snapshot (emptied);
   - prints anything on stderr while listing: restic skips an unreadable
     snapshot file with exit 0 and an `Ignoring "<id>"` line, so a damaged
     file would otherwise vanish from the listing;
   - holds a snapshot dated more than a day in the future (it would push
     real ones out of the off-site retention);
   - lost the newest recorded snapshot (a source's retention never forgets
     its newest) or more than half of the recorded ones.

   When every source passes, each record is rewritten with what was seen,
   even if the run fails later (a week without a copy must not make the
   source's own retention look like a loss). Nothing in this step writes to
   a source.
4. **Key.** Two value references (`key_id_reference`, default
   `backup-offsite-key-id`; `key_reference`, default `backup-offsite-key`),
   each requested with `broker::client::broker_uid` +
   `request_to_broker` (the socket must belong to the broker's own user, and
   the peer must run as it). `value_of` maps the answer: a non-empty value,
   or a refusal code to a fixed `KeyRefusal` (`locked`, `store_unreachable`,
   `missing` for `unknown_reference`/`not_found`/`missing` and for an `ok`
   answer without a value, `not_allowed`, `broker_unreachable`, `other`);
   the run stops and nothing is uploaded. There is no fallback source. The
   broker counts the refused request as waiting, as for any consumer.
5. **The bucket's usage** (`offsite/s3.rs`). With the key, the job signs
   (SigV4, path-style, `region` or `us-east-1`) `ListObjectVersions`,
   `ListMultipartUploads` and `ListParts` on the whole bucket of the
   destination and adds every version's size (current and noncurrent; delete
   markers have none) and every uploaded part. That is what the provider
   stores, unused restic data and hidden versions included. A listing that
   fails (endpoint down, TLS, a refused or wrong key, a provider without
   these calls) is `unreachable`; nothing is uploaded.
6. **Plan and size.** restic runs with a cleared environment: `PATH` from
   `path_env`, `HOME` the state directory, the key in `AWS_ACCESS_KEY_ID`
   and `AWS_SECRET_ACCESS_KEY` only for commands that reach the bucket,
   `--password-file` the source's password file, `--cache-dir <state>/cache`,
   `--retry-lock 10m`, `-o s3.region=…`. The key is never in an argument
   list, a file or a log line (logged restic stderr has any occurrence of
   it replaced). Per repository:
   - `--no-lock cat config` on `<destination>/<name>`: exit 0 opens it
     (its config id must match `<name>.offsite.json`, written the first time
     it is seen); exit 10 (no repository, restic ≥ 0.17) plans its creation,
     unless that record exists: a repository created before whose `config`
     is gone is an `init` failure, never a second `init` (which would write
     a new config and key next to the old data); exit 12 (wrong password) is
     `init`; anything else is `unreachable`;
   - `--no-lock snapshots --json` of the off-site repository, and the
     source snapshots it lacks (by `original`);
   - the upload bound: `stats --mode raw-data` of those snapshots on the
     source (their stored blob size, deduplicated among them), plus 2 % and
     1 MB. Blobs the bucket already holds are counted again, so the bound is
     high for an incremental night and exact for a first copy.

   A failure in any repository's plan stops the run before any upload:
   without every estimate the upload has no bound. Then `stored + upload`
   is checked: above `limit_bytes` (default 9 000 000 000) the run fails
   with `size_limit` and uploads nothing; at or above `warn_percent`
   (default 80) of the limit it is reported and the run continues. The
   status carries `stored_bytes`, `upload_bytes` and their sum.
7. **Copy and retention**, per repository; a job error in one repository is
   counted (`internal`) and the others go on.
   - `init --from-repo <source> --copy-chunker-params` when planned (same
     password as the source, so the copy deduplicates like the source), then
     `<name>.offsite.json` is written.
   - `--no-lock copy --from-repo <source> --from-password-file <file>`:
     copies only snapshots the off-site repository lacks. The source is read
     without a lock file; any stderr output fails the copy.
   - The off-site repository's own retention: `forget --keep-daily N
     --keep-weekly N --keep-monthly N --prune --max-unused <prune_max_unused>
     --max-repack-size <room>` (`[retention]`, default 7/4/12 like the
     ADR-039 repository; restic groups by host and paths). `room` is the
     limit minus the bucket's usage read again just before, minus the later
     repositories' estimates, minus 4 MB for index and snapshot files, so a
     prune's repack cannot cross the limit either (`--max-repack-size 0`
     repacks nothing and still deletes wholly unused packs; checked with
     restic 0.19.1). The retention never looks
     at what the source still holds: a lost, replaced or damaged source
     cannot delete off-site history.
8. **Status.** Written atomically (temporary file, rename). The process
   exits non-zero when the run failed, so `systemctl status` shows it.

### The sources are never locked (review M2)

restic creates a source repository's files as 0400 and its directories as
0700 (checked on scratch repositories with restic 0.19.1; the real
repositories were not inspected). A lock that a root run left in a source
would be a root-owned 0400 file that the Mac's backup user (SFTP) cannot
read, so its backup would fail on every lock check until someone removed
the file by hand; and the Mac's `forget --prune` (exclusive) would wait on
a running copy. The job therefore reads every source with `--no-lock`
(`cat config`, `snapshots`, `stats`, `init --from-repo`, `copy`), and the
main test runs the whole job against read-only source directories, where
a lock attempt fails. The cost of reading without a lock: if the source's
own prune deletes a pack while the copy reads it, that night's copy fails
(nothing partial is saved; a snapshot is written only after its data). The
timer (00:30 + up to 15 minutes, `TimeoutStartSec=4h`, so the run ends by
04:45) keeps clear of the ADR-039 backup (05:30, retrying for
`retry_minutes` = 60, then forget and prune). Other writers of the
homelab's own repository follow the same rule: schedule them outside
00:30–04:45, or accept an occasional failed copy.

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

1. Create the bucket (private) with a lifecycle rule that keeps only the
   latest version of each object (deletes hidden versions after a day) and
   aborts unfinished multipart uploads after a day; without it every prune
   adds billed versions instead of freeing space (the job counts them, so
   the size warning would come early and keep coming). Create an
   application key limited to that bucket that can list object versions and
   multipart uploads, read, write and delete. Store the key id and the
   application key in one item of the homelab's operational account,
   shared to the homelab's collection (ADR-045 §2).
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
4. On the homelab (the control plane), set `[backup] offsite_status =
   "/var/lib/nucleus-backup-offsite/status.json"`
   (`tools/deploy/nucleus.homelab.toml.example`). The Mac, a node in
   the final layout, does not set it
   (`tools/deploy/nucleus.mac.toml.example`). The `ssh:` form is for a
   single-machine install whose control plane is not the homelab.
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

The broker is not needed.

**Before touching the source repositories after a disk failure**, stop the
off-site timer: `systemctl disable --now nucleus-backup-offsite.timer`. The
job would refuse a new or emptied source anyway (`source_changed`, no
upload, no prune), but the bucket is then the only copy and nothing should
run against it unattended. To refill a replaced backup disk, `restic init
--from-repo <off-site> --copy-chunker-params` a new local repository at the
old path and `restic copy` from the bucket into it. The copies keep their
`original` ids, so the next off-site copy does not upload them again; the
new repository id still needs the acceptance below.

**Accepting a changed source.** After checking why the source changed
(`restic snapshots`, `restic check` on it), remove its record as root:
`rm /var/lib/nucleus-backup-offsite/repositories/<name>.source.json`. The
next run records the source as it is and copies it; the off-site snapshots
from before stay and age out under the off-site retention. Then re-enable
the timer.

## Tests

No test contacts a provider or reads a real repository or password.

- `chores/backup/src/offsite/tests.rs` starts an in-process fake S3 endpoint
  (axum on `127.0.0.1`: path-style buckets, PUT with AWS chunked upload
  encoding, ranged GET, HEAD, DELETE, ListObjectsV2 with delimiter and
  continuation, bucket location, ListObjectVersions with optional
  versioning, ListMultipartUploads and ListParts with seeded uploads, all
  paged). It checks every request's full SigV4 signature against the test
  application key: the canonical request (method, raw path, canonical
  query, the signed headers, which must include host, `x-amz-date` and
  `x-amz-content-sha256`), the payload hash against the body, and for a
  streaming upload every chunk signature in sequence. So the key id **and**
  the application key from the (fake) key source are proven to reach
  restic. Temporary restic repositories with synthetic passwords and a
  marker file are the sources.
  - `copies_each_repository_encrypted_without_writing_the_source_and_restores`:
    the sources are made read-only and are byte-for-byte unchanged after
    the run (no lock file); two repositories copied under their names; the
    upload bound is at least what was uploaded; no uploaded object and no
    file anywhere under the state directory (cache included) holds the key
    id or the key; a restore with only the restic password returns the
    file; a second run uploads nothing and counts what is stored; the
    status file carries no names or paths and round-trips.
  - `the_offsite_retention_is_its_own_and_ignores_what_the_source_forgets`:
    with `keep_daily = 3`, the oldest day is forgotten off-site by age; the
    source then forgets two snapshots and the off-site copies stay, compared
    by their `original` ids.
  - `a_replaced_emptied_or_damaged_source_stops_the_run_and_prunes_nothing`:
    six cases after a good first run (re-initialised at the same path,
    emptied, newest snapshot lost, most snapshots lost, a garbled snapshot
    file, a future-dated snapshot): the run fails with `source_changed`
    twice in a row, the key is not requested, the bucket receives no request
    and the off-site snapshots are the same. Removing the record accepts a
    re-initialised source; the old dated off-site snapshots survive and the
    new one is copied.
  - `a_source_whose_retention_forgets_a_few_snapshots_is_accepted`.
  - `the_size_check_counts_stored_versions_and_unfinished_uploads_and_refuses_to_cross_the_limit`:
    hidden versions and two unfinished uploads over several pages count;
    stored plus the upload above the limit uploads nothing (no PUT or
    DELETE); with a versioned bucket the job's usage equals current objects
    plus every replaced or deleted version plus the parts; the warning level
    reports and continues.
  - `a_locked_broker_or_a_missing_key_uploads_nothing`.
  - `a_wrong_key_an_unreachable_endpoint_or_a_refused_write_fails_the_run`:
    the right key id with a wrong application key (the fake rejects the
    signature) and a closed port are `unreachable`; a key that may not write
    gives `init`, then `copy` once the repository exists.
  - `a_created_offsite_repository_whose_config_is_gone_is_not_created_again`:
    `init`, and no new config or key object.
  - `a_missing_source_or_an_unprotected_restic_stops_the_run_before_the_key`.
  - `run_job_writes_a_config_failure_and_a_held_lock_writes_nothing`: the
    entry point writes a `config` status and fails; with the lock held it
    fails and writes no status.
  - `broker_responses_map_to_a_value_or_a_fixed_refusal`: the broker's wire
    answers (`{"ok":false,"error":"locked"}`, an `ok` answer without or with
    an empty value, unknown codes, a refusal that carries a value) through
    `value_of`, the mapping `BrokerKeys` applies after `request_to_broker`.
  - Configuration validation, the protected-file check (skipped, with a
    message, if the temp directory's ancestors fail the baseline), the broker
    client failing closed without a broker and on a socket of the calling
    user, the status locations, and the report.
  - `offsite::s3` tests: the signature of AWS's published SigV4 example
    request, endpoint parsing and the canonical query.
- `core/src/backup_offsite.rs` tests: one alert per failed run, recovery,
  the size warning period (with stored and upload bytes), overdue before and
  after a run, the new failure texts, the status parser's refusals.
- The restic integration tests are skipped (with a message) when
  `/usr/bin/restic` is not installed. They ran here with restic 0.19.1.

## Residuals and limits

- The real broker path (`BrokerKeys` against a broker running as its own
  user, with the consumer user) needs the OS users of ADR-045 and is not
  exercised by these tests: the socket checks refuse a socket of the test's
  own user. The answer mapping is tested on the wire form; the client
  functions are the ones the broker's own tests cover. A first manual run
  on the homelab is the check.
- The key lives in the job's memory and in the environment of its restic
  processes that reach the bucket for the run; root and the consumer user can read
  `/proc/<pid>/environ` of those processes. That is the consumer's
  ADR-045 trust boundary.
- The usage is what the S3 API lists. A provider that bills something the
  API does not list (minimum object sizes or durations, a deleted object
  billed until the end of a period) can bill more; the Verification item
  "the usage reported by the provider stays under 10 GB" stays a manual
  check in the provider's console. A provider without ListObjectVersions or
  ListMultipartUploads fails every run as `unreachable`.
- The upload bound counts the snapshots' whole data, not only what the
  bucket lacks; with sources near half the limit a night with new snapshots
  can be refused although the real delta would fit. The warning comes
  first.
- The source checks catch a replaced, emptied or damaged source and a sudden
  loss; a slow loss (under half of the snapshots per night, the newest
  kept) passes them, but never deletes anything off-site: the off-site
  retention is by age only. A file purged from the sources with `restic
  rewrite` stays off-site until its snapshots age out.
- The records under `repositories/` belong to the consumer user (0700); the
  workspace user cannot change them, so it cannot make a changed source
  look accepted. Losing the state directory loses the records: the next run
  accepts the sources as they are, and an off-site repository whose
  `config` is gone at that moment would be created again.
- The workspace user can read `status.json` but not write it (the state
  directory belongs to the consumer user). A user that could write it could
  only add or hide code-owned items and alerts; the overdue check still
  fires when no new run arrives.
- The locked-broker item of ADR-045 §4 is raised only where a workspace
  checks the homelab's broker; the off-site failure item (`no storage key:
  the login broker is locked`) and its alert cover the backup's wait in
  any case.
- The overdue check needs one observed run; a job that never ran once is not
  reported (the first manual run of the setup covers it).

## ADR-047: the backup on the homelab (2026-11-11)

With the control plane on the homelab (ADR-047), the homelab
backs itself up with the same `nucleus backup` job:

- `NUCLEUS_BACKUP_REPOSITORY` may be an absolute local path (a repository on
  the homelab's HDD). The HDD guard runs the same `findmnt` probe through
  `/bin/sh` instead of `ssh` (`guard::Repo::Local`), so a path on the root
  filesystem (the HDD not mounted) is refused exactly as over SSH.
- `[backup] password_file` replaces the login Keychain: an absolute (or
  `~/`) path to a regular file, not a link, readable by its owner only;
  restic gets `--password-file`. On a system other than macOS it is
  required. The SFTP options are passed only for an `sftp:` repository.
- `offsite_status` is the local status file there (`ssh:` with a local
  repository is refused: there is no other host to read it from).
- The Mac keeps its own backup of what only it holds, to its own
  repository on the homelab over SFTP, with a separate `snapshot_host`
  (`tools/deploy/nucleus.mac.toml.example`).

The job is generated for both platforms from `tools/jobs.toml` (job
`backup`, roles control and node).
