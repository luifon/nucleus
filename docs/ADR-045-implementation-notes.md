# ADR-045 implementation notes — parts 1 and 2

Date: 2026-11-11

This change builds two parts of [ADR-045](ADR-045-browser-logins-through-the-secret-store.md):

1. The credential cleanup scan (§5, ADR-028 Gate −1): `nucleus secrets scan`
   and a dry-run `nucleus secrets cleanup`.
2. The broker (§3, §4), tested against a fake secret store and a fake
   browser: `nucleus broker serve|status|unlock|lock|login`.

Nothing here modifies a transcript, the session index or the vault, creates
an OS user, or contacts Vaultwarden.

The first build was reviewed adversarially; the section "Review fixes" at
the end maps each finding to its change and its test.

## Part 1 — credential cleanup scan

Code: `core/src/credential_scan/` (`detect.rs`, `fingerprint.rs`, `scan.rs`,
`cleanup.rs`) and `core/src/cmd/secrets.rs`. The module is not named
`secrets` because the repository's `.gitignore` ignores every `secrets/`
folder.

### What it reads

`scan::Sources::discover` builds the list of stores from the workspace,
`$HOME` and the settings; each store has an id used in locations
(`transcripts-1`, `db-whatsapp`, …):

| Store kind | What |
|---|---|
| `claude_transcripts` | the Claude Code project folder of the workspace **and of every git worktree of the repository** (read from `.git/worktrees/*/gitdir`, no git command): JSONL transcripts, subagent transcripts, saved tool results, memory notes |
| `claude_history` | `~/.claude/history.jsonl` (prompts typed into Claude Code) |
| `codex_sessions`, `codex_history` | `~/.codex/sessions/**` and `~/.codex/history.jsonl` |
| `memory_notes` | the Tier-2 memory directory, when it is not inside a project folder already read |
| `session_index` | every `memory/session_index*.db` (the index and its kept copies): `turns_fts` rows, then the text columns of the other tables |
| `database` | every other `memory/*.db`: the text values of every column of every table, virtual tables included, their FTS shadow tables skipped |
| vault | every text file of the vault, including notes that vault search excludes and `.obsidian/`; `.git/` skipped |

Everything is opened read-only. Symbolic links are not followed. A JSONL
line is parsed and every string in it, **object keys included**, is scanned
with its JSON pointer; a line that does not parse is scanned as raw text.
A table that cannot be read by rowid, a store left out by a flag
(`--no-transcripts`, `--no-databases`, `--no-vault`) and places known to
hold copies that this scan does not read (`~/.claude/file-history`,
`shell-snapshots`, `debug`, `todos`, `paste-cache`, `memory/logs`) are listed
in the report as `not_scanned` and printed after the scan.

Tool input and output (Claude Code `tool_use`, `tool_result`,
`toolUseResult`; Codex function, shell, MCP and patch items and events) are
tool text; `.md` files are prose; other files of a transcript store are tool
text.

### Detection

| Rule | Applies to |
|---|---|
| `secret_filter` credential shapes (private keys, JWTs, provider key formats, `Bearer`, labeled values that look random) | every text |
| `.env` credential values (`CredentialRules`) | every text, as whole tokens |
| `label: value` rule of the vault credential-note detector (`vault::exclude::credential_value_spans`) | vault files; prose in transcripts, index rows and database values (values that name where a secret is kept are skipped) |
| Recovery and backup codes after a recovery-code label | every text |
| Promoted values (second pass) | every text, as whole tokens |

- **Promotion.** A first-pass value is searched everywhere in the second
  pass only when it is a provider shape, a `.env` credential value, a value
  in a vault credential note, or a labeled value or recovery code with no
  whitespace that passes `secret_filter::looks_random`, and it has at least
  8 characters (6 with letters and digits). Other labeled values (a word or
  a phrase after `senha:` or `token:`) stay single findings where they were
  written.
- **Whole tokens.** A `.env` or promoted value matches only when the
  characters before and after it are not `[A-Za-z0-9_-]`.
- **No merged ranges.** Hits of several rules on exactly the same range are
  one finding with several kinds; overlapping hits with different ranges
  stay separate findings, each with its own value and fingerprint.

`credential_value_spans` reports the byte ranges of the values the vault
detector accepts. `looks_like_credentials` keeps its exact behaviour (same
code, ranges discarded), and its tests pass unchanged.

### Grouping, labels and auto-classification

Findings with the same fingerprint form a group. For the operator, a group
shows:

- `env:<NAME>` when its value is the value of a `.env` variable (the whole
  `.env` is fingerprinted, every variable, not only credentials), or when
  its label ends with a variable's name (`env:<NAME> (older value)`, a value
  from before a rotation); groups of one variable are listed together;
- its most frequent label: the words before the separator, lowercase,
  passed through `secret_filter` redaction (shapes and `.env` values), at
  most 40 characters; plus the vault note names;
- counts per store, the first and last character classes, the first and
  last date found, and up to 20 session ids.

Groups are ordered and numbered by tier:

1. **decision**: in a vault credential note, a provider shape, a `.env`
   credential, or a random labeled value;
2. **review**: other findings without an auto reason;
3. **pii**: an e-mail address, JID or phone number (not a credential; the
   operator still decides);
4. **auto**: pre-marked `not_secret`, with the reason in the marks file.

Auto reasons (never applied to a decision-tier group, with one exception
below): `env-nonsecret:<NAME>` (equal to a `.env` value whose key is not a
credential key), `iso-date`, `version`, `path`, `url` (no user information,
query or fragment), `uuid`, `numeric-id` (17–20 digits), `git-object` (7–40
hex digits naming an object of the repository: the values go to `git
cat-file --batch-check` on stdin, never as arguments), `public-repo` (found
in a tracked file of the repository, searched in process), and
`likely-identifier` (letters, `_`, `-`, `.` only, not random, in 10 or more
transcript files). The exception: `env-nonsecret` and `git-object` decide
over a group whose only decision reason is "random labeled value". Dates,
versions, paths, URLs and personal information never count as random. A
UUID or a long number after a secret label stays a decision (many API
tokens are UUIDs); this deviates from the review's A2 on purpose. The scan
prints the count of groups per auto reason.

### What the report holds

- The stores read (id, kind, path), the vault path, the `not_scanned` list
  and the read counts.
- Per group: id, fingerprint, kinds, length, masked form, counts per source
  kind and per store, transcript-file count, vault files, credential-note
  flag, label, `env` name, tier and reasons, character classes, first and
  last date, sessions, and up to 500 locations (store, file, line, JSON
  pointer, byte offset; index store, rowid, session id and turn; database
  store, table, column and rowid; vault file and line).
- A pointer segment `#<n>` stands for the n-th member of an object; it
  replaces every key that is not a plain identifier or that holds a finding,
  so keys (file paths in `trackedFileBackups`, a credential used as a key)
  are not copied into the report. `in_key` marks a finding in the key
  itself.
- No value, no text around a value, and no unkeyed hash of a value.

The fingerprint is HMAC-SHA256 (first 128 bits) under a 32-byte random key
created once per machine at `.nucleus/secrets/fingerprint.key` (mode 0600,
created exclusively; refused when other users can read it). The report
records the key's id, and the cleanup refuses a report made under another
key. Anyone who can read both the key and a report can test guesses of a
weak password offline; both are readable only by the operator's user, who
can read the source stores anyway.

Files go to `<workspace>/.nucleus/secrets/` (mode 0700; a `.gitignore` with
`*` keeps them out of the private `.nucleus` repository):
`scan-<id>.json`, `marks-<id>.toml`, `cleanup-plan-<id>-<time>.json`. A scan
id is `YYYYMMDDTHHMMSSZ`; any other id, given or read from a report, is
refused before a path is built from it.

### Marks, `show` and the dry-run plan

The marks template lists the groups by tier. Decision, review and pii
groups are `"unmarked"`; auto groups are `"not_secret"` with `# auto:
<reason>`. Each line's comment shows the masked form, `env:` name, label,
counts per store and vault file names. The operator sets each group to
`"important"`, `"unimportant"` or `"not_secret"` and may change any
pre-filled one.

`nucleus secrets show <group> [--scan <id>]` prints what the report knows of
a group (label, `env` name, kinds, length, character classes, tier and
reasons, counts, first and last date, sessions). It never reads a store and
never prints a value or text around it, and it refuses to run when an agent
executable (the broker's list: `claude`, `codex`, `node`, …) is in its
process ancestry.

`nucleus secrets cleanup [--scan <id>] [--marks <file>]` refuses when the
marks file is missing, is for another scan, names an unknown group, has
another value, or leaves any group unmarked, and when the stores of this
workspace are not the ones the scan read. Then it scans the same stores
again with the same key and writes a plan:

- transcript edits: store, file, line, JSON pointers (values and keys),
  number of redactions, groups;
- index edits: store, rowid, session id, turn number, redactions, groups;
- database edits: store, table, column, rowid, redactions, groups;
- vault entries: important → `remove_after_rotation`; unimportant →
  `keep`, or `keep_but_not_excluded_from_search` when vault search does not
  exclude the note today;
- `not_secret` groups get no action anywhere and are only counted;
- groups no longer found, and the count of values new since the scan.

It modifies nothing. The redaction itself is the next change: a
format-aware JSONL rewriter (keys included) and `UPDATE`s of the index rows
and database cells, run with the bots stopped (ADR-028 Gate −1 step 2). The
ADR-023 index is not rebuildable (it keeps turns of deleted transcripts), so
its rows must be redacted in place.

## Part 2 — the broker

Code: `core/src/broker/`, `core/src/cmd/broker.rs`,
`core/src/operator_confirmation.rs`,
`nucleus-dashboard/api/src/handlers/broker.rs`.

### Process

- `nucleus broker serve --allowlist <file> [--socket <path>]` refuses to run
  as root and as a user the allowlist names as a client, as the operator or
  as a value consumer (a hidden `--same-user-for-testing` flag exists in
  debug builds only).
- At start: `RLIMIT_CORE` 0 (soft and hard), `PT_DENY_ATTACH` (macOS) or
  `PR_SET_DUMPABLE` 0 (Linux). `broker serve` and `secrets` print only the
  location of a panic, never its message.
- Starts locked. The unlocked store handle is held only in memory; `lock`
  drops it. Nothing is cached; each request fetches from the store and the
  value is zeroed when the request ends (`Secret`, `zeroize`; the request
  buffer, the serialized response and the response's copy of a value are
  zeroed too). The broker writes no file other than its socket. Audit lines
  go to the log (verb, uid, pid, executable, reference, result; never a
  value). Free text from the store or the browser goes only to the log,
  with credential shapes redacted and URL queries dropped; the caller gets
  a code and a fixed message.
- Every secret verb, and the unlock, first checks that the store answers;
  an unreachable store is a refusal (`store_unreachable`).

### Socket and callers

One JSON request line and one response line per connection. The caller is
the socket's peer uid and pid. From the pid the broker reads the process
chain to pid 1 twice (`proc_pidinfo` short info and `proc_pidpath` on macOS,
`/proc` on Linux) and treats a difference between the reads as unreadable.

The allowlist names three kinds of OS user, which must be different:

- `client_uids`: the workspace user. Login and status only.
- `operator_uid`: the operator's own account, **not** the workspace user
  (the allowlist refuses a client uid here). Unlock, lock, status.
- `consumer_uid` per `[[value]]` reference: the user the consumer runs as
  (root for the backup LaunchDaemon, or a dedicated user). Never a client
  or the operator.

| Verb | Allowed caller |
|---|---|
| `status` | a client or the operator |
| `unlock`, `lock` | the operator's uid, with no agent executable in the chain and every executable of the chain readable |
| `login` | a client uid (sessions included) |
| `value` | the reference's `consumer_uid` only (every client uid and the operator are refused first), running an executable registered for the reference whose path and every directory above it are owned by root or the broker user and not writable by others, with no agent executable in the chain |

Agent executables (`broker::peer::SessionExecutables`): basenames `claude`,
`codex`, `node`, `bun`, `deno`; paths containing `/claude/versions/`,
`/@anthropic-ai/claude-code/`, `/@openai/codex/`, `/.codex/`,
`/codex/bin/`; plus `session_executables` from the allowlist (basenames or
absolute directories). `node` counts whatever script it runs, because the
script path of another user's process is not readable.

The uid is the first check; the ancestry is a second layer. No process of
the workspace user gets a value or unlocks or locks the broker, whatever its
ancestry: a `tmux new-window`, a reminder condition, a double fork or
`DYLD_INSERT_LIBRARIES` into the registered executable all keep the
workspace uid. The workspace user cannot start a process as the consumer
user, cannot attach to one, and cannot replace its executable (the path
check covers every directory above it).

Five failed unlocks in a row block unlocks for 60 seconds; each further
block doubles the wait, up to a day, and only a successful unlock resets
it. `status` shows the failed unlocks since start and the remaining block.
Requests have no field for a URL, an origin or an item; unknown fields are
refused.

There is no `value` subcommand. A registered code path calls
`broker::client::value` in its own process; the client checks that the
socket belongs to the broker's user (below) before it sends the request.

### Unlock client

`nucleus broker unlock` checks, before it prompts for the master password:

1. the running binary and every directory above it are owned by root and
   not writable by others: the root-owned copy, run by absolute path
   (`/usr/local/libexec/nucleus/nucleus broker unlock`), not
   `target/release/nucleus` or anything on the workspace user's `PATH`;
2. the socket's owner is neither root nor the calling user, and the
   socket's directory and every directory above it are owned by root or that
   owner and not writable by others;
3. the allowlist (`--allowlist`, default `/etc/nucleus-broker/allowlist.toml`)
   is protected the same way, and the calling uid is its `operator_uid` and
   not a client.

It then reads the password from `/dev/tty` with echo off, byte by byte into
a zeroed buffer, connects, and sends only if the connected peer's uid
(`SO_PEERCRED` / `LOCAL_PEERCRED`) is the socket owner's. Because the
operator's account is not the workspace user, the shell the password is
typed into reads its startup files from the operator's home, which the
workspace user cannot write.

### Login verb

`broker::login::login` runs against the `LoginBrowser` trait:

1. Restrict requests: from the start of the context, every request to an
   origin outside the reference's origins (any frame, any resource, every
   redirect hop) is failed before it is sent. A 307/308 answer that would
   re-send the form body to another origin, and a page script that reads the
   filled field and sends it out, reach nothing. Blocked requests are
   counted in the audit log.
2. Navigate to the reference's login URL; every URL of the navigation must
   be on a permitted origin.
3. Before each fill: the top frame's URL, **every frame from the top frame
   to the field's frame**, and the form's submit destination (submitter
   `formaction`, else `form.action`, else the document URL) must be on a
   permitted origin. A form that would post elsewhere gets nothing typed.
4. Username first when present; when the password field is on the next
   page, submit the username and check that navigation.
5. Fill the password and submit only to the destination checked in step 3:
   the implementation reads the destination again in the same step as the
   submit and sends nothing when a script changed it. Check every URL of
   the submit navigation and the final URL.
6. A one-time-code field after the submit is `needs_operator`; a password
   field still present is `login_rejected`.
7. Return the context's storage state limited to the permitted origins.
   The context is closed on every path.

`nucleus broker login <reference>` merges that state into
`~/.nucleus/playwright-storage.json` (ADR-022): cookies and origin storage
of the reference's origins are replaced, the rest stays; written with mode
0600 through a rename, under an exclusive `flock` on
`playwright-storage.json.lock` (`tools/playwright-auth` should take the same
lock).

A cookie set for a parent domain (`.example.com`) is sent to the permitted
host, so it is handed over, and the session browser also sends it to other
subdomains of that domain.

### What the real browser must do

The trait is implemented only by the test fake. The real implementation
(next change) must:

- start Chrome as the broker's OS user with `--remote-debugging-pipe` (no
  TCP debugging port) and an in-memory context
  (`Target.createBrowserContext`), so no profile on disk holds cookies, and
  never with certificate errors ignored;
- implement `restrict_requests` with `Fetch.enable` for all request stages
  and patterns in every target of the context (auto-attached iframes and
  workers included) and `Fetch.failRequest` for every request whose origin
  is not permitted, before the first navigation;
- report every top-frame URL of a navigation (HTTP and script redirects),
  including a navigation the restriction blocked;
- report every frame from the top frame to a field's frame;
- read the submit destination and submit in one `Runtime.callFunctionOn`
  on the field's form, which compares the destination with the expected
  one and does nothing when it differs;
- fill by frame id and node id, and read the frame's security origin in the
  same step as the fill.

### Not built in this change

- The Vaultwarden adapter (`SecretStore`). `serve` runs with
  `NotBuiltStore`, which is always unreachable, and `NotBuiltBrowser`.
- The live login view (§6). A `needs_operator` login closes the context; the
  second step is lost until the live view exists.
- The WhatsApp alert for a locked broker with a waiting consumer and for
  repeated failed unlocks (§4): the alert needs a writer that the broker's
  OS user is allowed to reach. The "what needs you" items exist since the
  integration (below); the daily message carries them.
- The dashboard unlock and live-view input past the operator confirmation.
  Since the integration with ADR-040 (2026-11-11) the routes `POST
  /broker/api/unlock` and `POST /broker/api/live-view/input` check the
  dashboard's `OperatorGate` (401 locked, 403 no confirmation method or a
  cross-site request); past it they answer 501, because the broker accepts
  an unlock only from the operator's own OS user and the live view is not
  built. The placeholder `core/src/operator_confirmation.rs` is removed.
  Tests: `handlers::broker::tests`.
- The cleanup's redaction (Part 1 above).
- macOS code-signing checks of the consumer (hardened runtime, cdhash by
  audit token) and identification by audit token or pidfd instead of pid.
  With the consumer running as its own OS user they are a further layer,
  not the boundary.

## "What needs you" items (ADR-046, integration 2026-11-11)

`needs_you::sources::BrokerLogins` reports two unnumbered `login` lines:

- the broker is locked and refused login requests while locked since it
  started (`status` through the default socket, after the client's owner
  check; no socket: no broker, no line; an unreachable broker makes the
  source unreadable);
- the last `nucleus broker login` stopped at `needs_operator` and no login
  succeeded since: the login client records the time in chore state
  (`broker:operator-step`) and clears it on a success. The line names no
  reference; the operator logs in with `tools/playwright-auth`.

Tests: `needs_you::sources::connected_tests::logins_that_need_the_operator_are_listed`,
`the_socket_status_needs_the_brokers_own_socket`.

## OS user setup (documented, not performed)

Four OS users take part; none of them is created by this change:

| User | Runs | Can |
|---|---|---|
| the workspace user | Nucleus, the sessions, the bots | log in through the broker |
| `_nucleus-broker` | the broker | nothing else |
| the operator's own account | the unlock terminal | unlock, lock |
| the consumer user (root for a LaunchDaemon, or e.g. `_nucleus-backup`) | a registered value consumer | receive that reference's value |

macOS (as an administrator):

```sh
# Pick free uids/gids below 500 (hidden from the login window).
sudo dscl . -create /Groups/_nucleus-broker PrimaryGroupID 280
sudo dscl . -create /Users/_nucleus-broker UniqueID 280
sudo dscl . -create /Users/_nucleus-broker PrimaryGroupID 280
sudo dscl . -create /Users/_nucleus-broker UserShell /usr/bin/false
sudo dscl . -create /Users/_nucleus-broker NFSHomeDirectory /var/empty
sudo dscl . -create /Users/_nucleus-broker IsHidden 1
# Group of the users allowed to connect: the workspace user, the operator's
# account and the consumer user.
sudo dscl . -create /Groups/_nucleus-broker-clients PrimaryGroupID 281
sudo dseditgroup -o edit -a <workspace user> -t user _nucleus-broker-clients
sudo dseditgroup -o edit -a <operator account> -t user _nucleus-broker-clients
sudo dseditgroup -o edit -a <consumer user> -t user _nucleus-broker-clients
# Socket directory, allowlist, binaries (root-owned, not writable by others,
# and so is every directory above them).
sudo install -d -o _nucleus-broker -g _nucleus-broker-clients -m 0750 /var/run/nucleus-broker
sudo install -d -o root -g wheel -m 0755 /etc/nucleus-broker
sudo install -o root -g wheel -m 0644 allowlist.toml /etc/nucleus-broker/allowlist.toml
sudo install -d -o root -g wheel -m 0755 /usr/local/libexec/nucleus
sudo install -o root -g wheel -m 0755 target/release/nucleus /usr/local/libexec/nucleus/nucleus
```

- The operator's account is an account other than the workspace user, with
  its own home (for example the Mac's administrator account when the
  workspace runs as a standard user). The workspace user must not be able to
  write its home, its shell startup files or its Terminal profile. The
  operator unlocks from a terminal of that account (a login window session,
  or `ssh` from another device), by absolute path:
  `/usr/local/libexec/nucleus/nucleus broker unlock`.
- Check every directory above the copies: on an Intel Mac with Homebrew,
  `/usr/local` may be owned by the workspace user; then use a directory
  owned by root all the way up (for example `/opt/nucleus`), because the
  broker and the unlock client refuse an executable or allowlist under a
  directory others can write.
- `/var/run` is cleared at boot, so the launchd job creates
  `/var/run/nucleus-broker` before it starts the broker (a small wrapper run
  as root, or a `LaunchDaemon` with `UserName` `_nucleus-broker` preceded by
  a root `LaunchDaemon` that creates the directory).
- The broker runs as a `LaunchDaemon` with `UserName` `_nucleus-broker`,
  `--socket-mode 660`, and the Rule 5 environment (`PATH`).
- A value consumer is a root-owned copy too (ADR-028 §2), run by a
  `LaunchDaemon` as its `consumer_uid` (`UserName`, or root). The workspace
  user cannot start or inject into it. Sign it with the hardened runtime
  (`codesign -s - --options runtime`) as a further layer.

Linux (homelab): the same with `groupadd`/`useradd --system --shell
/usr/sbin/nologin nucleus-broker` (and a consumer user), a systemd unit with
`User=nucleus-broker`, `RuntimeDirectory=nucleus-broker`,
`RuntimeDirectoryMode=0750`, `LimitCORE=0`, and
`AmbientCapabilities=CAP_SYS_PTRACE` so the broker can read
`/proc/<pid>/exe` of other users' processes. Without that capability every
chain reads as incomplete and `unlock`, `lock` and `value` are refused. The
operator unlocks from an SSH session of the operator's own account.

## Residuals

- The value verb no longer has the same-user residual of ADR-028 §2 and
  ADR-045 Consequences: no process of the workspace user can receive a
  value. ADR-045's text should say so when it is accepted. What remains is
  root, the consumer user and the broker user, which are outside the threat
  model of a session.
- The broker identifies the caller by the pid of the socket's peer
  credentials; the chain is read twice to detect a reused pid. A process
  that passes its connected socket to another process of the same uid and
  exits is within that uid's rights, so this matters only inside the
  consumer user and the operator's account.
- A login session can request a login for any allowed reference and then
  act on the site as the operator (ADR-045 Consequences); the binding limits
  which sites, not what is done there.
- The scan reads the stores listed above; the places in `not_scanned` hold
  copies it does not read. "None remains in transcripts or the index" after
  the cleanup holds for the scanned stores only.

## Verification (ADR-045) — what this change tests

| ADR-045 item | Test |
|---|---|
| Destination binding | `broker::testing::tests::destination_binding_refuses_and_sends_nothing_outside`: redirect at entry, form in a frame of another origin, a permitted frame inside a frame of another origin, a form that posts to another origin (nothing typed), a script that changes the form's destination after the fill (nothing sent), a 307 from the permitted endpoint (the hop is blocked before it is sent); no request with or without the password leaves for another origin; a request with a URL or origin field is refused. `a_page_script_cannot_send_the_password_out`. Both fail with the old order (fill, submit, check afterwards). |
| Value verb refusal | `value_verb_serves_only_the_consumer_user`: the consumer user's launchd job passes; the workspace user running the registered executable from launchd, a tmux window or a reminder condition, the operator, another uid, the consumer under a claude or node ancestor, an unregistered executable, an incomplete chain, and a registered executable owned by the workspace user are refused. `allowlist::tests::*` (consumer uid never a client or the operator; ancestors of a protected file). |
| Collections | `collections_limit_what_a_machine_fetches` |
| Nothing on disk | `hardening_sets_no_core_dumps` (runs `harden()` in a child process: core limit 0 soft and hard, not dumpable on Linux). `socket_round_trip_with_peer_credentials` shows only the socket in the socket's directory with the fake store and browser; the real store and browser are not built and need their own check. |
| Outage | `unreachable_store_refuses_everything` |
| Dashboard confirmation | `operator_confirmation::tests::fails_closed_until_adr040`; dashboard `handlers::broker::tests::both_routes_refuse_without_the_confirmation` |
| Locked start | `starts_locked_and_the_operator_unlocks` (refusal while locked, counters, the workspace user and sessions cannot unlock or lock, login only for clients); `failed_unlocks_back_off_and_the_back_off_grows`; `the_unlock_client_sends_nothing_to_a_socket_that_is_not_the_brokers` |
| No value in context | `login_hands_back_only_storage_state_for_the_reference_origins` (exact cookie and origin lists with other sites and subdomains present in the context); `store_and_browser_errors_reach_the_caller_as_codes_only` |
| Cleanup | `credential_scan::scan::tests::*` (every store kind, `.env` values named, promotion, auto reasons and tiers, public repository, JSON keys, scan ids, no store modified); `detect::tests::*` (whole tokens, no merged ranges, labels); `cleanup::tests::*` (refusal without complete marks, dry-run plan across stores, `not_secret` left everywhere, another key or other stores refused) |

Not tested here (need the real browser, Vaultwarden, ADR-040 or ADR-046):
hostile page scripts against a real browser, the operator step and its
routing, the passkey fallback, the "what needs you" item and WhatsApp
alert, and the redaction after marking.

## Review fixes

| Finding | Change | Test |
|---|---|---|
| H1 value verb bypass through tmux, reminder conditions, `DYLD_*` | `[[value]]` has `consumer_uid`; `value` refuses every client uid and the operator before anything else and serves only the consumer uid; ancestry and executable checks stay as a second layer | `value_verb_serves_only_the_consumer_user`; `allowlist::tests::parses_and_validates` |
| H2 password sent before the destination check | request restriction for the whole login; submit destination checked before any fill and again atomically at the submit; frames checked from the top | `destination_binding_refuses_and_sends_nothing_outside`, `a_page_script_cannot_send_the_password_out` (fail on the old order) |
| M1 only `claude` counts as a session | `SessionExecutables`: `codex`, `node`, `bun`, `deno`, install paths, allowlist entries | `peer::tests::codex_node_and_listed_executables_are_sessions` |
| M2 master typed into a workspace-writable client | operator uid must not be a client; unlock client checks its own binary path, the allowlist, the socket owner and the peer uid before prompting | `the_unlock_client_sends_nothing_to_a_socket_that_is_not_the_brokers`, `starts_locked_and_the_operator_unlocks` |
| M3 lock and guessing from detached processes | workspace uid cannot lock or unlock; back-off doubles across blocks up to a day; failed-unlock counter in `status`; alert not built (§4 writer) | `failed_unlocks_back_off_and_the_back_off_grows` |
| M4 stores not scanned | store discovery (worktree project folders, both histories, Codex sessions, T2 notes, every `session_index*.db`, every `memory/*.db`); `not_scanned` list | `discovers_every_store`, `finds_every_copy_and_groups_by_fingerprint`, `dry_run_plan_lists_every_copy_and_changes_nothing` |
| M5 no "not a credential" mark | `not_secret` mark: no action, counted | `not_secret_is_left_everywhere` |
| M6 noise | D1 promotion rule, D2 whole tokens, D3 no merged ranges; G1 `env:` names and older values, G2 labels, G3 tiers; A1–A4 auto reasons with counts; `secrets show` | `only_random_or_credential_values_are_promoted`, `literals_match_only_as_whole_tokens`, `overlapping_different_ranges_stay_separate`, `env_values_are_found_and_named`, `auto_classification_and_tiers`, `public_repo_values`, `detect::tests::labels` |
| L1 JSON keys | keys scanned; `#<n>` segments; `in_key` | `json_keys_are_scanned_and_not_copied_into_pointers` |
| L2 file-only protection check | `check_protected_path` checks every ancestor (sticky directories accepted), canonical paths only; used for the allowlist, consumers, the unlock binary | `allowlist::tests::load_refuses_a_writable_ancestor` |
| L3 identity by pid | not changed (audit token / pidfd); the uid boundary of H1 and M2 makes it a further layer | — |
| L4 free text to the caller | codes and fixed messages; detail to the log, redacted | `store_and_browser_errors_reach_the_caller_as_codes_only` |
| L5 non-zeroed copies | request read into a zeroed fixed buffer; response buffer and value zeroed; tty read byte by byte into a zeroed buffer; transcript lines and database values held in zeroed buffers | — (memory) |
| L6 panic output | `quiet_panics` in `secrets` and `broker` | — |
| L7 scan id | `valid_scan_id` before every path built from an id | `scan_ids_are_validated`, `refuses_a_report_of_another_key_or_other_stores` |
| L8 storage-state merge race | `flock` on `playwright-storage.json.lock` | `storage_state::tests::concurrent_merges_lose_nothing` |
| L9 frame ancestry | `FieldHandle::frames`, every frame checked | `destination_binding…` (`nested-frame`) |
| L10 usage text, test flag | `value` removed from the usage; `--same-user-for-testing` only in debug builds | — |
| T1–T6 | `harden()` in a child process; `submit-out` now expects nothing typed and nothing sent; exact storage-state lists; consumer owned by the workspace user refused and broker uid distinct from the client; the socket test's claim narrowed; `.env` values in the scan tests | as above |
