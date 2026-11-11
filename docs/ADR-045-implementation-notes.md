# ADR-045 implementation notes — parts 1 and 2

Date: 2026-11-11

This change builds two parts of [ADR-045](ADR-045-browser-logins-through-the-secret-store.md):

1. The credential cleanup scan (§5, ADR-028 Gate −1): `nucleus secrets scan`
   and a dry-run `nucleus secrets cleanup`.
2. The broker (§3, §4), tested against a fake secret store and a fake
   browser: `nucleus broker serve|status|unlock|lock|login`.

Nothing here modifies a transcript, the session index or the vault, creates
an OS user, or contacts Vaultwarden.

## Part 1 — credential cleanup scan

Code: `core/src/credential_scan/` (`detect.rs`, `fingerprint.rs`, `scan.rs`,
`cleanup.rs`) and `core/src/cmd/secrets.rs`. The module is not named
`secrets` because the repository's `.gitignore` ignores every `secrets/`
folder.

### What it reads

- Every regular file below the workspace's Claude Code transcript folder
  (`session_index::transcripts_dir`), so subagent transcripts and saved tool
  results are included. Symbolic links are not followed. A JSONL line is
  parsed and every string in it is scanned with its JSON pointer; a line
  that does not parse is scanned as raw text.
- The `turns_fts` rows of `memory/session_index.db`, opened read-only.
- Every text file of the vault, including notes that vault search excludes
  and the `.obsidian/` folder (plugin settings can hold tokens). `.git/` is
  skipped. Binary and non-UTF-8 files are skipped and counted.

### Detection

| Rule | Applies to |
|---|---|
| `secret_filter` credential shapes (private keys, JWTs, provider key formats, `Bearer`, labeled values that look random) | every text |
| `.env` credential values (`CredentialRules`) | every text |
| `label: value` rule of the vault credential-note detector (`vault::exclude::credential_value_spans`, the same rules as `looks_like_credentials`) | vault files; user and assistant text in transcripts and index rows (values that name where a secret is kept are skipped) |
| Recovery and backup codes after a recovery-code label | every text |
| Every value found by the rules above (second pass) | every text |

Tool input and output in transcripts (`tool_use`, `tool_result`,
`toolUseResult`) do not get the `label: value` rule, because code such as
`password: String` matches it. They do get the second pass, so a value that
the first pass found in a vault note is also found where a tool result
quoted that note. Values searched in the second pass have at least 8
characters, or at least 6 with letters and digits.

`credential_value_spans` is new: the vault detector now reports the byte
ranges of the values it accepts. `looks_like_credentials` keeps its exact
behaviour (it is the same code with the ranges discarded), and its tests
pass unchanged.

### What the report holds

- Per group (one fingerprint): id (`G0001`, …), fingerprint, kinds, length,
  masked form (`kinds, N characters`), count, counts per store, the vault
  files that hold it, whether one of them is a credential note, and up to
  500 locations (transcript file, line, JSON pointer and byte offset; index
  rowid, session id and turn number; vault file and line).
- Vault credential notes in which no value was located, for review by hand.
- No value and no unkeyed hash of a value.

The fingerprint is HMAC-SHA256 (first 128 bits) under a 32-byte random key
created once per machine at `.nucleus/secrets/fingerprint.key` (mode 0600,
created exclusively; refused when other users can read it). The report
records the key's id, and the cleanup refuses a report made under another
key. Anyone who can read both the key and a report can test guesses of a
weak password offline; both are readable only by the operator's user, who
can read the source stores anyway.

Files go to `<workspace>/.nucleus/secrets/` (mode 0700; a `.gitignore` with
`*` keeps them out of the private `.nucleus` repository):
`scan-<id>.json`, `marks-<id>.toml`, `cleanup-plan-<id>-<time>.json`.

### Marks and the dry-run plan

The marks template lists every group as `"unmarked"`, with a comment that
shows the masked form, the counts per store and the vault file names. The
operator sets each to `"important"` or `"unimportant"`.

`nucleus secrets cleanup [--scan <id>] [--marks <file>]` refuses when the
marks file is missing, is for another scan, names an unknown group, has
another value, or leaves any group unmarked. Then it scans the same stores
again with the same key and writes a plan:

- transcript edits: file, line, JSON pointers, number of redactions, groups;
- index edits: rowid, session id, turn number, number of redactions, groups;
- vault entries: important → `remove_after_rotation` (the operator removes
  the value after storing it in Vaultwarden and rotating it); unimportant →
  `keep`, or `keep_but_not_excluded_from_search` when vault search
  (`Exclusions::load`, path and content rules) does not exclude the note
  today;
- groups no longer found, and the count of values that are new since the
  scan (run a new scan to mark them).

It modifies nothing. The redaction itself is the next change: a
format-aware JSONL rewriter and an `UPDATE` of the index rows, run with the
bots stopped (ADR-028 Gate −1 step 2). The ADR-023 index is not rebuildable
(it keeps turns of deleted transcripts), so the index rows must be redacted
in place; a rebuild would lose rows.

## Part 2 — the broker

Code: `core/src/broker/`, `core/src/cmd/broker.rs`,
`core/src/operator_confirmation.rs`,
`nucleus-dashboard/api/src/handlers/broker.rs`.

### Process

- `nucleus broker serve --allowlist <file> [--socket <path>]` refuses to run
  as root and refuses to run as a user the allowlist names as a client or
  as the operator (a hidden `--same-user-for-testing` flag exists for local
  checks).
- At start: `RLIMIT_CORE` 0, `PT_DENY_ATTACH` (macOS) or
  `PR_SET_DUMPABLE` 0 (Linux).
- Starts locked. The unlocked store handle is held only in memory; `lock`
  drops it. Nothing is cached; each request fetches from the store and the
  value is zeroed when the request ends (`Secret`, `zeroize`). The broker
  writes no file other than its socket. Audit lines go to the log (verb,
  uid, pid, executable, reference, result; never a value).
- Every secret verb, and the unlock, first checks that the store answers;
  an unreachable store is a refusal (`store_unreachable`).

### Socket and callers

One JSON request line and one response line per connection. The caller is
the socket's peer uid and pid. From the pid the broker reads the process
chain to pid 1 twice (parent with `proc_pidinfo` short info and executable
with `proc_pidpath`, both readable for another user's processes on macOS;
`/proc` on Linux) and treats a difference between the reads as unreadable.

| Verb | Allowed caller |
|---|---|
| `status` | a client uid or the operator uid |
| `unlock`, `lock` | the operator uid, with no `claude` executable in the chain and every executable of the chain readable |
| `login` | a client uid (sessions included) |
| `value` | an executable registered for the reference, owned by root or the broker user and not writable by group or others, with no `claude` executable in the chain |

Five failed unlocks in a row block unlocks for 60 seconds. Requests have no
field for a URL, an origin or an item; unknown fields are refused.

There is no `value` subcommand. A registered code path calls
`broker::client::value` in its own process, so the broker checks that
process.

### Login verb

`broker::login::login` runs against the `LoginBrowser` trait:

1. Navigate to the reference's login URL; every URL of the navigation must
   be on a permitted origin.
2. Before each fill, the top frame's URL and the URL of the frame that holds
   the field must be on a permitted origin.
3. Username first when present; when the password field is on the next page,
   submit the username and check that navigation.
4. Fill the password, submit, check every URL of the submit navigation and
   the final URL.
5. A one-time-code field after the submit is `needs_operator`; a password
   field still present is `login_rejected`.
6. Return the context's storage state limited to the permitted origins
   (cookies sent to a permitted host, per-origin storage of a permitted
   origin). The context is closed on every path.

`nucleus broker login <reference>` merges that state into
`~/.nucleus/playwright-storage.json` (ADR-022): cookies and origin storage
of the reference's origins are replaced, the rest stays; written with mode
0600 through a rename.

A cookie set for a parent domain (`.example.com`) is sent to the permitted
host, so it is handed over, and the session browser also sends it to other
subdomains of that domain.

### What the real browser must do

The trait is implemented only by the test fake. The real implementation
(next change) must:

- start Chrome as the broker's OS user with `--remote-debugging-pipe` (no
  TCP debugging port) and an in-memory context
  (`Target.createBrowserContext`), so no profile on disk holds cookies;
- report every top-frame URL of a navigation (HTTP and script redirects);
- fill by frame id and node id, and read the frame's security origin in the
  same step as the fill, so a navigation between the check and the fill
  cannot redirect the input.

### Not built in this change

- The Vaultwarden adapter (`SecretStore`). `serve` runs with
  `NotBuiltStore`, which is always unreachable, and `NotBuiltBrowser`.
- The live login view (§6). A `needs_operator` login closes the context; the
  second step is lost until the live view exists.
- The "what needs you" item and the WhatsApp alert for a locked broker with
  a waiting consumer (§4). The broker counts refusals while locked
  (`refused_while_locked` in `status`); the alert needs a writer that the
  broker's OS user is allowed to reach.
- The dashboard unlock and live-view input. The routes `POST
  /broker/api/unlock` and `POST /broker/api/live-view/input` call
  `operator_confirmation::require_operator_confirmation`, which refuses
  every request until ADR-040 is built, and answer 403.
- The cleanup's redaction (Part 1 above).

## OS user setup (documented, not performed)

The broker needs its own OS user so the workspace user cannot read its
memory, its environment or its files.

macOS (as an administrator):

```sh
# Pick a free uid/gid below 500 (hidden from the login window).
sudo dscl . -create /Groups/_nucleus-broker PrimaryGroupID 280
sudo dscl . -create /Users/_nucleus-broker UniqueID 280
sudo dscl . -create /Users/_nucleus-broker PrimaryGroupID 280
sudo dscl . -create /Users/_nucleus-broker UserShell /usr/bin/false
sudo dscl . -create /Users/_nucleus-broker NFSHomeDirectory /var/empty
sudo dscl . -create /Users/_nucleus-broker IsHidden 1
# Group of the client users (the workspace user) for the socket.
sudo dscl . -create /Groups/_nucleus-broker-clients PrimaryGroupID 281
sudo dseditgroup -o edit -a <workspace user> -t user _nucleus-broker-clients
# Socket directory and allowlist.
sudo install -d -o _nucleus-broker -g _nucleus-broker-clients -m 0750 /var/run/nucleus-broker
sudo install -d -o root -g wheel -m 0755 /etc/nucleus-broker
sudo install -o root -g wheel -m 0644 allowlist.toml /etc/nucleus-broker/allowlist.toml
```

- `/var/run` is cleared at boot, so the launchd job creates
  `/var/run/nucleus-broker` before it starts the broker (a small wrapper run
  as root, or a `LaunchDaemon` with `UserName` `_nucleus-broker` preceded by
  a root `LaunchDaemon` that creates the directory).
- The broker runs as a `LaunchDaemon` with `UserName` `_nucleus-broker`,
  `--socket-mode 660`, and the Rule 5 environment (`PATH`).
- The broker's binary is a root-owned copy outside the workspace (for
  example `/usr/local/libexec/nucleus/nucleus`), not `target/release/nucleus`,
  so the workspace user cannot replace it. Registered `value` consumers are
  root-owned copies too (ADR-028 §2).
- The unlock comes from the operator's terminal: `nucleus broker unlock`
  prompts for the master password with echo off.

Linux (homelab): the same with `groupadd`/`useradd --system --shell
/usr/sbin/nologin nucleus-broker`, a systemd unit with
`User=nucleus-broker`, `RuntimeDirectory=nucleus-broker`,
`RuntimeDirectoryMode=0750`, `LimitCORE=0`, and
`AmbientCapabilities=CAP_SYS_PTRACE` so the broker can read
`/proc/<pid>/exe` of the workspace user's processes. Without that
capability every chain reads as incomplete and `unlock`, `lock` and
`value` are refused.

## Residuals

- The ancestry check refuses a process a session started directly. A
  process that detaches from its session (double fork, `setsid`) is
  re-parented to launchd and has no `claude` ancestor; a process that runs
  or injects into a registered executable is that executable. ADR-028 §2
  records this; it is not tested as refused.
- The broker cannot read the `NUCLEUS_SESSION` marker of another user's
  process (macOS hides it), so a session is recognized by its `claude`
  executable only.
- The pid is read from the socket's peer credentials at accept time; the
  chain is read twice to detect a reused pid, but a process that passes the
  connected socket to another process and exits is within the same-user
  residual.

## Verification (ADR-045) — what this change tests

| ADR-045 item | Test |
|---|---|
| Destination binding | `broker::testing::tests::destination_binding_refuses_and_types_nothing`: redirect at entry, login form in a frame of another origin, submit to another origin; a request with a URL or origin field is refused |
| Value verb refusal | `value_verb_serves_only_registered_programs_outside_sessions`: registered executable passes; the same executable under a session, a `claude` process, an unregistered executable, an incomplete chain, and a registered executable writable by others are refused |
| Collections | `collections_limit_what_a_machine_fetches` |
| Nothing on disk | `socket_round_trip_with_peer_credentials` (only the socket is written); `hardening_sets_no_core_dumps` |
| Outage | `unreachable_store_refuses_everything` |
| Dashboard confirmation | `operator_confirmation::tests::fails_closed_until_adr040`; dashboard `handlers::broker::tests::both_routes_refuse_without_the_confirmation` |
| Locked start | `starts_locked_and_the_operator_unlocks` (refusal while locked, counter, session and other-user refusal, lock) |
| No value in context | `login_hands_back_only_storage_state_for_the_reference_origins` (the response holds no secret; values went only into permitted frames; only the reference's cookies and origins) |
| Cleanup | `credential_scan::scan::tests::finds_every_copy_and_groups_by_fingerprint` (fixture transcript, index and vault note); `cleanup::tests::*` (refusal without complete marks, dry-run plan, no store modified, another key refused) |

Not tested here (need the real browser, Vaultwarden, ADR-040 or ADR-046):
hostile page scripts against a real browser, the operator step and its
routing, the passkey fallback, the "what needs you" item and WhatsApp
alert, and the redaction after marking.
