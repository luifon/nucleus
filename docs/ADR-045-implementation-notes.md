# ADR-045 implementation notes

**2026-12-05 update.** ADR-040 was withdrawn. References below to tool
approval requests, delete escalations, reminder-command authorization, and
the session write sandbox describe the earlier implementation. Dashboard
operator authentication uses `[operator_auth]` and `nucleus operator-auth`.
2026-12-09 (ADR-052, ninth round): the dashboard's operator authentication
was removed; `[operator_auth]` is retired and `nucleus operator-auth` is gone.
Every dashboard confirmation, TOTP code, passkey and device cookie below
describes the removed implementation.


Date: 2026-11-11

These changes build [ADR-045](ADR-045-browser-logins-through-the-secret-store.md):

1. The credential cleanup scan (§5, ADR-028 Gate −1): `nucleus secrets scan`
   and a dry-run `nucleus secrets cleanup`.
2. The broker (§3, §4), tested against a fake secret store and a fake
   browser: `nucleus broker serve|status|unlock|lock|login`.
3. The secret-store adapter for the Bitwarden protocol (Part 3).
4. The broker's own Chrome over the DevTools protocol (Part 4).
5. The locked-broker item and alert (§4, ADR-046) (Part 5).
6. The cleanup's redaction step (§5 step 3) (Part 6).
7. The dashboard lock, the failed-unlock item, the live login view, and an
   optional dashboard unlock that is off by default (§4, §6, ADR-040 §6)
   (Part 7).

No test contacts Vaultwarden, creates an OS user, or reads or writes real
transcripts, indexes or vault notes: the adapter runs against a fake server,
the redaction against temporary copies.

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

- **Labeled values are trimmed and judged** (`detect::trim_value`,
  `detect::code_or_placeholder`). A value of the labeled shape or of the
  vault `label: value` rule loses surrounding whitespace, a quote or
  backtick pair, a leading quote, and at its end quotes, backticks,
  backslashes, `,` `;` `.` `:` and a closing bracket without its opening
  partner (`!` and `?` stay); it ends before a `, ` or `; ` clause. It is
  then dropped when it is code (a call, member access or indexing whose
  first name starts in lowercase, `_` or `$`; a snake_case,
  SCREAMING_CASE, camelCase or PascalCase identifier; a `$`, `${…}`,
  `%NAME%`, `$env:` or `@name` variable; a template slot such as `{{…}}`,
  `#{…}`, `%(x)s`, `<…>`; a type name such as `Option<String>`, `&str`,
  `string[]`, `[u8; 32]`, `a | b`; a code operator; a leading keyword such
  as `await`, `new`, `Some`), a reference (`$(…)`, a path, a single word), or
  a stand-in: the vault's `is_placeholder`, a mask (`xxx`, `***`, `...`),
  words such as `changeme`, `your_`, `example`, `dummy`, `redacted`, `fake`,
  `sample`, or a common documentation value (`hunter2`, `abc123`,
  `12345678`, …). The labeled shape's value must still pass `looks_random`
  after the trim. Provider shapes are kept except values with `example` in
  them (`AKIA…EXAMPLE`); an e-mail address keeps a documentation domain and
  is classified as personal information.
- **Promotion.** A first-pass value is searched everywhere in the second
  pass only when it is a provider shape, a `.env` credential value or a
  value in a vault credential note, and it has at least 8 characters (6 with
  letters and digits). A value found only by a `label: value` rule or the
  recovery-code rule is never promoted, however random it looks: those
  rules also match code and tool output, and a promoted value is searched
  in every store. It stays a single finding where it was written.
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

1. **decision**: a provider shape or a `.env` credential value (confidence
   `high`); a value in a vault credential note, or a random value labeled
   with the name of a `.env` credential variable, an older value from
   before a rotation (`medium`); a random labeled value found outside the
   session transcripts and indexes — in the prompt histories, the memory
   notes, the databases or the vault (`low`). A label-only match in a
   Claude Code or Codex session transcript or a session index (model
   output, tool output, code review) is not a decision reason; such a group
   is tier `review` unless another reason holds. Decision groups are sorted
   by confidence, then by the number of reasons, then by how many places
   hold the value;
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

### Keys that are public by design

`credential_scan::public_keys` classifies two provider shapes by what the
key is. Nothing of a value or a claim reaches the report, the marks file,
`show` or the output: the check returns a fixed kind.

- **Supabase API keys** (`supabase_key`, on every value; recorded in
  `ValueFacts::public`). The JWT payload is decoded in memory (base64url,
  at most 8 KiB, zeroed after) and read for `iss` and `role`; other claims
  are checked only for presence (`serde::de::IgnoredAny`, never copied).
  Role `anon` → tier `auto`, reason `supabase-anon`, whatever other reasons
  the group has (a `.env` credential value, a credential note, a label):
  the key is in every web client of the project and grants only what
  row-level security allows. Only an API key can be `anon` (fix round M3):
  the issuer must be `supabase` with a `ref` claim, or `supabase-demo` (the
  self-hosted defaults, which have no `ref`), and none of the session
  claims `sub`, `session_id`, `email`, `phone`, `aud`, `amr`, `aal`,
  `is_anonymous`, `user_metadata`, `app_metadata` may be present. The
  project's auth URL (`https://<ref>.supabase.co/auth/v1`) issues users'
  access tokens, and a custom access-token hook can give such a token the
  role `anon`; it is a bearer secret for that user's rows, so that issuer
  never makes a key `anon`. Role `service_role` → reason
  `supabase-service-role` added, confidence `high`, with any of the three
  issuers (the conservative direction). Other roles and issuers stay as
  before (provider shape, `high`). The role claim is read without the
  signature check: it is in the signed part, so a token whose role was
  changed no longer verifies. Duplicate claims fail the parse (not
  classified).
- **Google browser keys** (`google_browser_context`, on each
  `credential-google` finding; recorded in `Finding::browser_key`). Only
  evidence a server key cannot have counts (fix round M1, M2):
  - `maps-js`: the key is the `key=` parameter of a
    `maps.googleapis.com/maps/api/js` URL on the same line, or its label is
    a client-side Maps name: a bundler's public prefix (`NEXT_PUBLIC_`,
    `VITE_`, `REACT_APP_`, `EXPO_PUBLIC_`) and a name ending in
    `MAPS_API_KEY`, or `googleMapsApiKey`. A label with `server`,
    `backend`, `geocod`, `places`, `routes`, `secret`, `private` or
    `admin` never counts (Google documents separate, IP-restricted server
    keys for the Maps web services; those are secrets).
  - `firebase-web`: the key is the `apiKey` property of an object (inside
    the same braces, up to 2000 bytes each side; braces inside quoted
    strings and `//` or `/* */` comments do not count, review round 2 N8)
    that also has an `authDomain` on `firebaseapp.com` or `web.app`; or
    it is a
    `*FIREBASE_API_KEY=` line in a block of adjacent `*FIREBASE_*=` lines
    (up to 12 each side) that holds a `*FIREBASE_AUTH_DOMAIN=` on those
    domains. A `GEMINI_API_KEY=` line under a Firebase block, an `apiKey`
    in another object, and `FIREBASE_ADMIN_API_KEY` are not browser keys.
  A group gets `review = "google-browser-key:<context>"` only when every
  finding of the group has a browser context: one occurrence never changes
  the reasons of the other copies. Such a group drops `provider-shape` and
  `random-labeled`, and drops `env-credential` only when the `.env` name
  itself names a browser key (`browser_key_env_name`: a public Maps name,
  or a name ending in `FIREBASE_API_KEY` without a server word). Tier
  `review`, never `not_secret`, because the HTTP referrer restriction that
  makes the key safe is set in the Google Cloud console and the key does
  not show it. A credential note or an older `.env` value keeps the group a
  decision. The marks line says `# google-browser-key:<context> (public in
  web pages; check its HTTP referrer restriction)`; the scan prints the
  count per review reason.
- Every other provider shape is unchanged.

Tests: `public_keys::tests::*` (roles and issuers, look-alike hosts, a
session token, malformed tokens, each browser context and the contexts that
are not one; fix round: `user_tokens_with_the_anon_role_are_not_anon_keys`,
`server_keys_near_browser_key_words_are_not_browser_keys`),
`scan::tests::public_by_design_keys_are_classified_by_what_they_are`
(synthetic tokens through a full scan: `anon` as a `.env` value and in a
vault note is `auto`, `service_role` is a high decision, a session token
stays a provider shape, the Maps and Firebase keys are `review`, a bare key
stays a decision, and the report, the marks file and `show` hold no value,
no token part and no claim) and
`scan::tests::one_browser_context_does_not_change_the_other_copies` (a key
in a Firebase configuration and alone elsewhere stays a decision; a key in
a Firebase configuration whose `.env` name is `GEMINI_API_KEY` keeps
`env-credential`; one whose `.env` name is
`NEXT_PUBLIC_FIREBASE_API_KEY` is `review`).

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

The marks template lists the groups by tier, the decision groups first under
one heading per confidence (`# high confidence: <n>`). Decision, review and
pii groups are `"unmarked"`; auto groups are `"not_secret"` with `# auto:
<reason>`. Each line's comment shows the confidence and reasons (decision
groups), the masked form (kinds and length), `env:` name, label, the total
count of places and stores, counts per store and vault file names. The scan
prints the decision count per confidence. The operator sets each group to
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
`nucleus-dashboard/api/src/handlers/broker.rs` (the ADR-040 §6 gate is
`nucleus-dashboard/api/src/handlers/operator_gate.rs`).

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
7. Return the context's storage state limited to the permitted origins,
   unless the context's state holds the password in any common encoding
   (`secret_in_state`, nothing returned). The context is closed on every
   path.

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

Part 4 implements this list (`ChromeBrowser`); it was the brief for it:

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

### Not built

- The visible-window fallback for device-bound passkeys (§6): the broker's
  browser is always headless.
- macOS code-signing checks of the consumer (hardened runtime, cdhash by
  audit token) and identification by audit token or pidfd instead of pid.
  With the consumer running as its own OS user they are a further layer,
  not the boundary.

The live login view, the dashboard unlock and lock, and the failed-unlock
item are built: Part 7.

## Part 3 — the secret-store adapter

Code: `core/src/broker/vaultwarden/` (`mod.rs`, `crypto.rs`; the fake server
`fake.rs` and `tests.rs` are test-only).

The allowlist gets a `[store]` section (it is protected like the rest of the
file, so the workspace user cannot point the broker, and the password hash
it sends, at another server):

```toml
[store]
url = "https://vault.example.com"      # https only, no credentials, no query
email = "machine-a@example.com"        # the machine's operational account
organization_id = "<uuid>"             # the organization of §2
device_id = "<uuid>"                   # optional, stable device id
ca_file = "/etc/nucleus-broker/ca.pem" # optional CA, protected; replaces the public roots
kdf = "argon2id"                       # required: the account's KDF, "pbkdf2" or "argon2id"
kdf_iterations = 3                     # required minimum (PBKDF2: at least 600000)
kdf_memory_mib = 64                    # argon2id only, required minimum
kdf_parallelism = 4                    # argon2id only, required minimum
```

Without `[store]` the broker runs with `NotBuiltStore` (always
unreachable).

| Verb | Requests |
|---|---|
| ping | `GET /alive` |
| unlock | `POST /identity/accounts/prelogin` → master key (PBKDF2-SHA256 with the lowercase e-mail as salt, or Argon2id with SHA-256 of it), server hash (one PBKDF2 round salted with the password); `POST /identity/connect/token` (password grant, `client_id=cli`) → access and refresh tokens, encrypted user key and private key; `GET /api/accounts/profile` → the organization's key (RSA-OAEP-SHA1 under the account's public key) |
| fetch | `GET /api/ciphers/<id>`; the item's own key first when it has one |

- **Memory only.** After the unlock the adapter keeps the organization key
  and the tokens; the master key, the stretched key, the user key and the
  private key are zeroed as soon as the organization key is decrypted. No
  cookie store, no proxy from the environment, no redirects followed, no
  cache: each fetch is a request.
- **Cipher strings.** Type 2 (AES-256-CBC + HMAC-SHA256): the MAC is checked
  in constant time before decryption. Types 0 and 1 are refused. Type 4 is
  RSA-OAEP-SHA1.
- **KDF pin and bounds.** The prelogin answer is refused before anything
  is derived unless it is the pinned kind with at least the pinned
  iterations, memory and lanes, so a hostile server or a man in the middle
  cannot get a server hash computed with weaker work (review M2). A missing
  or incomplete pin is an allowlist error. Built-in bounds: PBKDF2
  600 000–2 000 000 rounds; Argon2id 2–10 passes, 15–1 024 MiB, 1–16 lanes.
  A server cannot make the broker spin or allocate without limit.
- **Trust.** With `ca_file`, only those authorities are trusted (the
  built-in public roots are off), so a public CA cannot issue for the
  store's name (review L7). Without it, the public roots apply.
- **Bounded answers.** Prelogin, token and profile answers are read up to
  64 KiB, an item up to 1 MiB, into zeroed buffers; a larger answer is an
  error (review L6).
- **Collections (§2).** Only an item whose `organizationId` is the
  configured organization is accepted; the server's 400/403/404, an item of
  another organization and the account's own items are `not_found`. The id
  must be letters, digits and `-` before it goes into a path.
- **Errors.** Transport failures are `store_unreachable`; 400/401 on the
  token request, or a user key that does not decrypt, are `bad_unlock`
  (they count towards the unlock back-off). An expired access token is
  renewed with the refresh token; when that fails the operator unlocks
  again.
- Each unlock with no `device_id` registers a new device on the server.

`value` fields: `password`, `username`, `notes`, or a custom field matched on
its decrypted name.

## Part 4 — the broker's own browser

Code: `core/src/broker/chrome/` (`mod.rs` launcher, `cdp.rs` connection,
`context.rs` login context, `proxy.rs` egress proxy, `scripts.rs` page
functions; `fake_cdp.rs`, `tests.rs` and `real_tests.rs` are test-only).

Allowlist: `[browser] executable = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"`
(absolute, canonical, protected like the allowlist). Without it the broker
runs with `NotBuiltBrowser` and every login fails.

**One browser process per login.** `new_context` starts the executable as the
broker's user with `--remote-debugging-pipe` (the protocol runs over fds 3
and 4, only the broker holds the other ends; no TCP port), `--headless=new`,
a fresh `--user-data-dir` from `tempfile` (mode 0700, removed at close), an
environment of only `PATH` and the broker's own `HOME`, no extensions, sync,
background networking, component updates, pings, crash reporter or password
store. Certificate errors are never ignored outside the tests. The login
runs in an in-memory browser context (`Target.createBrowserContext`). Close
disposes the browser context, sends `Browser.close`, waits up to
`EXIT_LIMIT` (10 seconds) for the process to exit, kills it only when it is
still running after that, and removes the profile directory. A context
dropped without `close` (a panic, the runtime shutting down while a step is
held) and a failed `CdpContext::open` kill the process at once; they leave
only the profile directory, which `TempDir` removes.

**Why `HOME` is the broker's own.** With any other `HOME`, macOS finds no
login keychain and shows a "Keychain Not Found" dialog when Chrome starts.
`--use-mock-keychain` and `--password-store=basic` keep the browser away
from the keychain itself. No test or production path starts the browser
with another `HOME`.

**Why `MacAppCodeSignClone` is disabled.** On macOS Chrome copies its app
bundle at every start into
`<user temp>/../X/<bundle id>.code_sign_clone/code_sign_clone.XXXXXX` and
deletes the copy only on a normal exit, so every killed browser left one
copy behind. The copy keeps the main executable as a hard link of the
installed one, so a folder cannot be matched to the process that made it
and deleted afterwards. The feature is in the only `--disable-features`
argument: the browser makes no copy, and a killed browser leaves nothing
behind. The copy only keeps a long-running browser's code signature valid
across an update of the installed app; a login's browser lives for one
login. The real-Chrome suite leaves no new clone folder.

**Arming every target before it runs.** Browser-level `Target.setAutoAttach`
with `waitForDebuggerOnStart` (pages, frames, workers, shared and service
workers): each new target is attached paused; a guard task enables
`Fetch.enable` (every URL, request stage) in it, sets the same auto-attach
in it (frames in other processes, nested), and only then sends
`Runtime.runIfWaitingForDebugger`. A target whose interception cannot be
turned on is never resumed.

**Request decisions.** The guard answers every `Fetch.requestPaused` at once
(it does not wait behind other commands): `Fetch.continueRequest` when the
URL's origin is permitted, otherwise `Fetch.failRequest` (`BlockedByClient`)
and the URL goes to the blocked list. Until `restrict_requests` the list is
empty: everything fails (fail closed). Redirect hops arrive as new requests,
so a 302 or a 307 to another origin is failed before it is sent.

**Egress proxy (second layer).** The browser uses a per-login proxy on the
loopback interface for every scheme, loopback included
(`--proxy-bypass-list=<-loopback>`), with WebRTC limited to proxied TCP and
DNS prefetch off. The proxy accepts only `CONNECT host:port` for the
permitted origins and refuses everything else (plain HTTP, `GET ws://`,
other hosts and ports, an IP literal for a permitted name). It covers what
interception does not see: WebSocket handshakes, WebRTC, requests of targets
that are not attached. Host names are resolved by the proxy.

**Navigation tracking.** The top frame's URL list is the document requests
of the main frame (blocked ones included) and every committed top-frame
navigation (`Page.frameNavigated`), so HTTP, meta and script redirects are
all listed; a blocked navigation commits `chrome-error://…`, which is not a
permitted origin. A navigation settles when the main frame stopped loading
and nothing happened for 750 ms (45 s limit); a submit waits at least 2 s for
a navigation to start.

**Page functions in an isolated world.** Finding fields, filling, reading the
submit destination, submitting and reading `localStorage` run in an
isolated world the broker creates per frame (`Page.createIsolatedWorld`), so
a page that replaces `requestSubmit`, `URL` or a value setter in its own
world changes nothing. The form and the document are read through prototype
functions (`Element.prototype.getAttribute.call(form, "action")`), because a
named control (`<input name="action">`) shadows a form's properties in every
world. The fill checks `location.origin` against the permitted origins in
the same call; submit re-reads the destination in the same call and does
nothing when it changed. A form-less page (a JavaScript login) is
submitted by clicking a visible button named like a login button; its
destination is the document URL.

**Frames.** Fields are searched in every frame, top frame first, including
frames in other processes (their own session's frame tree). A field's
`frames` list is every frame URL from the top frame to its own.

**Storage state.** `Storage.getCookies` for the browser context (Playwright
cookie format; session cookies get `expires: -1`) and `localStorage` of
every frame on a permitted origin; then `limited_to` the reference's
origins as before. Before that, the whole state (every cookie name, value,
domain and path, every storage key and value) is searched for the password
as it is, in any letter case, percent-encoded (both encodings), JSON-escaped,
base64 or base64url at any alignment inside a longer encoded text, and hex.
A hit fails the login with `secret_in_state` and nothing is handed over
(review M1: a page that copies the typed value into a cookie or
`localStorage` would otherwise put it into the session's storage-state
file). The username is not searched: sites keep it in cookies routinely.

**Targets that cannot be armed.** Pages, frames and the three worker types
get interception and their own paused auto-attach (workers start nested
workers) before they run. A target whose `Fetch.enable` or auto-attach
fails, and a target of any other type (worklets, `other`), is never let run
(review L3). Downloads are denied for the context
(`Browser.setDownloadBehavior`, review L4). A context dropped without
`close` (a panic) still kills its browser, stops its proxy and removes its
profile (`Drop`, review L1). The CDP pipes are created close-on-exec
atomically on Linux (`pipe2`); on macOS pipe creation and the spawn run
under one lock, and the copies made for `dup2` are closed in the child
(review L2). The egress proxy drops a client that sends no request head
within 5 s and accepts at most 64 connections at once (review L8).

**Tests.** No Chrome or Chromium is installed on this Linux machine, so the
driver is tested against `fake_cdp`, a scripted protocol peer over an
in-memory pipe that behaves as Chrome does for the parts used (paused
auto-attach, request pauses that wait for the decision, redirect hops,
out-of-process frames, isolated worlds). Removing the origin check in the
guard makes three of its tests fail. The fake applies the fill's origin
check and the submit's destination comparison only when the page
function's text still contains them, so deleting either line from
`scripts.rs` fails `destination_binding_on_the_real_driver` or
`the_fill_refuses_a_frame_that_moved_after_the_check` (review T2). That is a
tripwire on the text, not an execution of the JavaScript: what the
functions do in a page (isolated world, prototype getters against clobbered
forms, `location.origin` from the frame) is checked by real Chrome only.

`real_tests.rs` runs the login against two local HTTPS servers (a site with
hostile scripts and a collector that must receive nothing). Its tests are
`#[ignore]`d, so `cargo test` lists them as ignored, never as passed, and
with `--ignored` they fail when `NUCLEUS_TEST_CHROME` is unset (review T1).
Each case expects one exact failure: `/framed` (a frame of another origin,
blocked before it loads) is `no_login_form`; a form in an `about:srcdoc`
frame and in a `data:` frame, which do load, is `destination_refused`; a
page that copies the typed value into a cookie and `localStorage` is
`secret_in_state`. Two more cases: a page that starts a dedicated worker
logs in, the worker runs (its request to the site arrives) and its request
to the collector is blocked; a username that the form's own validation
refuses is reported as a browser error and the site receives no POST.

```sh
NUCLEUS_TEST_CHROME="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
  cargo test -p nucleus-core broker::chrome::real_tests -- --ignored --test-threads=1
```

**Run on the Mac, 2026-11-11 (Google Chrome 157.0.8103.50): 5 passed.** The first run failed
all three original tests with `login_rejected`, and found two faults:

- **The test username was not an e-mail.** The site's username field is
  `type=email`; `requestSubmit` runs the form's constraint validation and
  cancels the submit of `agent-user` without a request, so the page still
  showed the password field. The fixture now uses an `example.com`
  address. The driver also reported this as `login_rejected`, which names
  the wrong cause: the submit function now checks the form's validity
  first (unless the form or the submitter disables validation) and
  returns `{invalid: true}`, which the driver reports as a browser error
  ("the form's own validation refused the typed values; nothing was
  sent"). Test: `real_browser_reports_a_form_that_refuses_the_values`.
- **Dedicated workers never ran.** Chrome accepts `Target.setAutoAttach`
  on a worker session, but a dedicated worker has no `Fetch` domain
  (`'Fetch.enable' wasn't found`), so the guard recorded an error and left
  every dedicated worker paused: a login page that needs one would have
  failed. The run showed that a dedicated worker's requests are paused by
  the interception of the page that started it (the worker's request to
  the collector arrived as `Fetch.requestPaused` on the page's session).
  The guard now lets a dedicated worker run without its own `Fetch.enable`
  when it was attached from an armed page or frame session; a dedicated
  worker started by another worker, and every other target whose
  interception fails, still stays paused. The fake browser models this
  (`Fetch.enable` fails on dedicated worker sessions;
  `workers_are_armed_and_other_targets_stay_paused` adds a nested worker
  that must stay paused). Test: `real_browser_arms_and_runs_a_worker`.

## Part 5 — the locked-broker item and alert

Code: `core/src/broker/alert.rs`; `status` fields in
`core/src/broker/{protocol,service}.rs`; the call in
`chores/reminders/src/lib.rs` (`due`) and `core/src/cmd/broker.rs`.

- `status` now carries `locked_episode` (a random id of the current locked
  period, new at start and at each lock; absent while unlocked) and
  `waiting` (secret requests refused in that period). Both are visible to
  clients.
- `broker::alert::check` (workspace user) asks for `status` and keeps
  `memory/broker_waits.db` (`broker_waits`: id, episode, opened_at, waiting,
  alert_outbound_id, closed_at). A locked period with `waiting > 0` opens
  one row and queues one WhatsApp alert to `dm` through `outbound_queue`
  (`enqueue_text_once`, dedup key `broker-locked:<episode>`; target policy
  and secret filter apply). The text is code-owned (`ALERT_TEXT`) plus the
  bare `NUCLEUS_PUBLIC_URL/needs-you` link when that variable is set. An
  unlock, or another period, closes the open rows. Without
  `memory/whatsapp.db` the row is still opened; the alert goes out on a
  later check once the queue exists.
- The check runs in the reminders minute tick (before the due reminders,
  10 s limit, failures logged, never failing the tick; only when the broker
  socket exists), after a `nucleus broker login` refused with `locked`, and
  by hand with `nucleus broker alert-check`.
- `memory/broker_waits.db` is migrated by the ADR-020 runner
  (`alert::SCHEMA`, v1 `adr045-broker-waits`, v2 adds the failed unlocks, Part 7) and listed in the ADR-043
  registry (`nucleus/src/schemas.rs`), so an install snapshots it like the
  other stores.
- `alert::open_waits()` lists the open rows (`id`, `waiting`, `opened_at`),
  read-only; ADR-046's "login steps" source reads it (below).
- `check` asks for `status` only after the client's owner check
  (`client::broker_uid`, `request_to_broker`): a socket that another user
  put at the path cannot open rows or queue alerts.
- A value consumer (the backup job) refused while locked counts as waiting;
  the alert comes from the next minute tick.

## Part 6 — the cleanup's redaction

Code: `core/src/credential_scan/redact.rs`; `nucleus secrets cleanup
--apply --bots-stopped [--vault-important]` in `core/src/cmd/secrets.rs`.

- **Refusals, before anything is read or written:** no marks file, a marks
  file for another scan, an unmarked or unknown group, another fingerprint
  key, other stores than the scan read, an agent session in the caller's
  ancestry, and no `--bots-stopped`. The dry-run plan is written first.
- **Stopped, checked (review M5):** after the plan and before any write,
  `require_quiet` refuses while any process of the operator's OS user has
  a store file open (a transcript, a file below a store directory, a
  database or its `-wal`/`-shm`/`-journal`; `/proc/<pid>/fd` on Linux,
  `lsof` elsewhere, and a failing `lsof` refuses), while any `claude` or
  `codex` process of that user runs (executable name or the npm package in
  the command line), or while a `nucleus*` tmux session exists.
  `--bots-stopped` stays as the operator's confirmation. A process that
  opens a store after the check is not seen; the size, modification time
  and inode check per file remains.
- **Targets:** the fingerprints of groups marked `important` or
  `unimportant`. The detector is the scan's own pass-2 detector
  (`scan::second_pass_detector`, the same promotion pass), so the cleanup
  finds exactly what the scan found. A hit is replaced only when its
  fingerprint is a target; overlapping target ranges are merged. The
  replacement is `[REDACTED-CREDENTIAL]` (`detect::REDACTED`), which the
  detector never reports.
- **Transcript stores:** a JSONL line that parses is rewritten string token
  by string token (keys included): each token is decoded, redacted and
  encoded again with `serde_json`; every other byte of the line, and every
  line without a value, stays as it was (key order, numbers, escapes of
  other strings). A line that is not JSON and any other file are redacted as
  text. A file is written next to itself (same mode) and renamed over the
  original only when its size, modification time and inode are unchanged
  since it was read; otherwise it is listed under `changed_during_run` and
  the command fails.
- **Databases (session indexes included):** one connection,
  `secure_delete=ON`, every text cell (FTS5 columns included) updated in one
  transaction, then `INSERT INTO t(t) VALUES('optimize')` for every FTS5
  table so old index segments holding the terms are rewritten, `wal_checkpoint(TRUNCATE)`,
  `VACUUM`, and another truncate. The test checks the raw bytes of every
  database and WAL file, the FTS terms included. Every checkpoint reads its
  result row: it must report no busy reader and every frame checkpointed,
  and the WAL must be empty at the end, else the command fails with "in
  use" (review M4: SQLite reports a blocking reader in that row, not as an
  error, and the old pages would stay in the main file). One checkpoint
  runs before the transaction, so a reader that holds a snapshot is found
  before anything is written; one that appears later fails the run after
  the commit, and a second run completes the cleanup.
- **Vault:** unimportant values stay. Important values are removed from a
  note only with `--vault-important` (after storing and rotating them);
  `.git/` is not touched.
- **Check:** the stores are searched again with the detector built before
  the writes (review M3: a new scan would rebuild its search list from the
  redacted stores, and a value whose only labeled copy was removed would no
  longer be searched for). `remaining` counts values of target groups still
  found outside the vault (inside it for important ones with
  `--vault-important`), and `remaining_at` lists where (no values, at most
  200), so a JSONL file the redaction skipped because it is not UTF-8 is
  named. The command writes `cleanup-applied-<scan>-<time>.json` (counts and
  locations only) and fails when anything remains.
- Replacement files get a random temporary name, so a file left by a
  crashed run does not block the next one, and the directory is synced
  after each rename (review L10).
- The rename leaves the old file's blocks to the file system; the old
  contents are not overwritten on disk (nor in backups and snapshots made
  before the cleanup).

## Part 7 — the dashboard unlock, the failed-unlock item and the live login view

Code: `core/src/broker/{service,protocol,login,browser,alert}.rs`,
`core/src/broker/chrome/context.rs` (`CdpLiveView`), `core/src/local_peer.rs`,
`core/src/cmd/broker.rs` (`login`),
`nucleus-dashboard/api/src/handlers/broker.rs`, the dashboard's logins page
(`nucleus-dashboard/web/src/pages/LoginsPage.tsx`, `lib/liveView.ts`,
`components/OperatorConfirm.tsx`). Tests: `broker::live_tests`,
`broker::alert::tests`, `local_peer::tests`, dashboard
`handlers::broker::tests`, `web/src/lib/liveView.test.ts`; real Chrome:
`chrome::real_tests::real_browser_live_view_finishes_a_second_step`
(ignored here, run on the Mac).

### The dashboard as a broker caller

**Default (review of Part 7, recommended default; the operator can switch
it):** the allowlist has no `[dashboard]`, or has one without `unlock`.
The master password is typed only in a terminal of the operator's own OS
user (`/usr/local/libexec/nucleus/nucleus broker unlock`, locally or over
`ssh` from the phone or laptop), as in Part 2. The workspace user's
dashboard (the one every session can reach) is never a broker dashboard:
its logins page shows the state and says to unlock and lock in a terminal.

The live view and the dashboard lock are offered only by a dashboard that
runs as **its own OS user** (for example `_nucleus-dashboard`), from the
root-owned copy of `nucleus`, behind the tailnet proxy:

```toml
[dashboard]
uid = 281                                         # the dashboard's own OS user
executable = "/usr/local/libexec/nucleus/nucleus" # the root-owned copy
# unlock = true                                   # opt in: unlock from that dashboard too
```

The allowlist refuses a `[dashboard]` uid that is a client (the workspace
user), the operator, root or a consumer. So the boundary is the uid, which
no workspace-user process can take (review H2: before, any workspace-user
process outside a session's ancestry that ran the registered binary passed
as the dashboard and could lock, guess unlocks, watch the step and type
into it). The executable (protected, checked at each request) and an
ancestry without an agent stay as further layers.

| Verb | Allowed caller |
|---|---|
| `unlock` | the operator's uid; the dashboard only with `unlock = true` |
| `lock` | the operator's uid, or the dashboard |
| `steps`, `step_frame`, `step_input` | the dashboard only |
| `status` | clients, the operator and the dashboard; `dashboard` and `dashboard_unlock` say what **the caller** may do |
| `login_continue` | a client uid |

- `unlock` while unlocked answers `already_unlocked` and tries nothing
  (review M6: a guess while unlocked would never reach the failed-unlock
  item).
- The terminal and the dashboard have **separate back-offs** (5 failures,
  60 s doubling up to a day): failed dashboard unlocks cannot block the
  terminal. Both count in `failed_unlocks` and `failed_in_episode`, and a
  success resets both.
- `nucleus broker lock` now checks the socket's owner and peer like
  `unlock` before it sends.

**How to switch.**

- *Live view and lock from the dashboard user* (unlock still in a
  terminal): deploy the logins dashboard (`tools/broker/deploy-logins-dashboard.sh`,
  "Logins dashboard deployment" below), add the `[dashboard]` section it
  prints, and restart the broker (it reads the allowlist at start).
- *Unlock from that dashboard as well*: add `unlock = true` to
  `[dashboard]`. Only that dashboard (its own OS user, its own protected
  page directory, hardened, reached from another device) then shows the
  unlock field.
- *Back to the default*: remove `unlock` (or the whole section) and
  restart the broker.

### Dashboard routes

`/broker/api/state` (no confirmation: locked or unlocked, store reachable,
waiting, failed unlocks, open steps, and whether the broker accepts this
dashboard and its unlock). Every other route runs two checks before
anything is sent:

1. **Through the proxy, from another device** (`local_peer::proxy_refusal`,
   review M1). These routes are served only on the dashboard's **proxy
   socket** (`NUCLEUS_DASHBOARD_PROXY_SOCKET`, a Unix socket of mode 0600
   that the tailnet proxy, running as root, connects to). A request is
   accepted only when it came over that socket, the socket's peer
   credentials name a proxy uid (`NUCLEUS_DASHBOARD_PROXY_UIDS`, default
   `0`), and the client the proxy forwarded (the last `X-Forwarded-For`
   entry, the one the proxy writes) is not an address of this machine
   (`getifaddrs`, loopback included). Anything else answers 403
   `not_through_proxy`: a connection to the loopback TCP port from any
   process of any user, a process of this machine going through the proxy
   (`curl $NUCLEUS_PUBLIC_URL/broker/api/lock` arrives from the machine's
   own tailnet address), a missing or unreadable forwarded client. So the
   live view is used from the phone or another computer on the tailnet,
   never from the machine that runs the sessions. No ancestry check of a
   loopback caller is made (review M1, M2): a detached process or any
   request through the proxy would pass one.
2. **ADR-040 §6** (`OperatorGate`, 401/403 as for approvals).

The unlock route also asks the broker's `status` first and refuses (403
`not_allowed`) unless `dashboard_unlock` is true, before it reads the body:
the workspace user's dashboard never receives a master password.

Then the request goes to the broker after the owner check of
`client::broker_uid` / `request_to_broker`, at every request
(`SocketBroker`; `NUCLEUS_BROKER_SOCKET` overrides the default path).

| Route | Broker verb |
|---|---|
| `POST /broker/api/unlock` `{master}` | `unlock` |
| `POST /broker/api/lock` | `lock` |
| `GET /broker/api/steps` | `steps` |
| `GET /broker/api/live-view/{step}/frame?after=<seq>` | `step_frame` (waits up to 2 s for a newer frame) |
| `POST /broker/api/live-view/{step}/input` `{events}` | `step_input` |

Broker refusals map to HTTP codes (`not_allowed` 403, `bad_unlock` 422,
`locked` 409, `store_unreachable` 503, `step_ended` 410, `bad_request` 400,
others 502); the message is the broker's fixed text. The wire types are
ts-rs (`BrokerView`, `BrokerUnlockReq`, `LoginStep`, `LiveFrame`,
`LiveFrameResp`, `LiveInputEvent`, `LiveInputReq`).

### The master password on the dashboard path

Only with `[dashboard] unlock = true`, on the dashboard of its own OS user.

- The page keeps it in the input element only (no React state), reads it
  once when sent and clears the field first. The field is a text field
  drawn as dots (`-webkit-text-security: disc`), so the browser does not
  offer to save it as a password (review L3), and it is not inside a
  `<form>`.
- The route reads the body (JSON only, at most 16 KiB) chunk by chunk into
  one zeroed buffer of fixed capacity (no growth, so no freed copy), parses
  it into a `Secret` with `deny_unknown_fields`, answers a body that does
  not parse with a fixed message, and sends it once on one connection. The
  request line is written into one zeroed allocation of fixed capacity that
  refuses to grow (`client::request_line`, review M5). It is never logged,
  stored or echoed; `TraceLayer` logs no bodies.
- A dashboard started with the proxy socket hardens itself at start
  (`broker::harden`: `RLIMIT_CORE` 0, `PR_SET_DUMPABLE` 0 on Linux,
  `PT_DENY_ATTACH` on macOS) and refuses to start unless its page directory
  (`NUCLEUS_DASHBOARD_WEB_DIST`), every file in it and every directory above
  it belong to root or to its own user and are not writable by group or
  others (review H1: a page the workspace user can rewrite could send the
  typed password anywhere).
- Residuals: the browser's own copies (the JavaScript string until
  collected), hyper's receive buffers, and serde_json's scratch buffer when
  the password has escapes are not zeroed.

### Failed unlocks (review M3)

`status` carries `failed_in_episode` (failed unlocks in this locked period).
`broker_waits` gets two columns (migration v2 `adr045-broker-failed-unlocks`:
`failed`, `failed_alert_outbound_id`). A locked period with a failed unlock
opens its row like a waiting consumer does, and queues one WhatsApp alert of
its own (`FAILED_ALERT_TEXT`, dedup `broker-failed-unlock:<episode>`). The
"what needs you" line of such a row names the failed unlocks. The minute
tick runs the check, and a failed unlock from the dashboard runs it at once.

### Operator steps and the live login view

- `login::login_or_hold`: a login that ends at a one-time-code field keeps
  its context instead of closing it (`Outcome::Held`). The broker starts the
  context's live view (`BrowserContext::live_view`) and records a step
  (random id, reference, 15-minute deadline). At most 2 steps are held; a
  third `needs_operator` closes its page and has no step. A browser without a
  live view (the fakes of `testing`) closes it too.
- The `login` response is `needs_operator` with `step`. `nucleus broker
  login` then routes the step (below), records the "what needs you" line,
  and waits with `login_continue`.
- **Routing (§6, built 2026-11-11; `broker::steps`).** The route comes from
  the process tree with the approvals hook's `CallerContext::detect`: the
  operator's interactive session is **chat**, everything else (bots,
  reminder fires, task workers, pipeline steps, a detached process) is
  **background**. A chat login tells its session to tell the operator in
  the chat now (with `NUCLEUS_PUBLIC_URL/logins?step=<id>` when set) and
  that WhatsApp follows after `[approvals] chat_whatsapp_after_minutes`
  (default 10); a background login tells the session the operator was told
  on WhatsApp. Each step is a row of `operator_steps` in
  `memory/broker_waits.db` (migration 3: step id, route, opened, notice due,
  the notice's outbound row, end and reason). A background row's notice is
  due at once and queued while the row is opened; a chat row's is due after
  the chat minutes. When `login_continue` returns, the client records the
  end (`logged_in`, or the broker's error code); a step that ended is
  answered and never gets a notice. The reminders minute tick
  (`steps::tick`) queues due notices and first closes a row older than the
  broker's step lifetime plus a minute as `expired`, so a step whose client
  died is not announced late. Notices are code-owned (`NOTICE_BACKGROUND`,
  `NOTICE_CHAT_WAITING`) with the logins-page link on its own line, queued
  once per step (dedup `broker-step:<id>`, source `broker`) to the
  operator's DM through `outbound_queue`; they never name the reference.
  Without the bot's database the row waits for a tick that has one. The
  operator answering in the chat in words does not end the step: only the
  step's end does.
  - The chat wait is the setting clamped to at least 1 and at most the
    step lifetime minus 2 minutes (`steps::chat_wait_minutes`, 13 with the
    15-minute lifetime; review M3). The setting is shared with approvals,
    where 20 or 30 is plausible; unclamped, a value of 15 or more meant the
    notice was due when the tick was already closing the row. The texts
    name the clamped minutes.
  - Links (review H2): the logins-page link comes from `NUCLEUS_PUBLIC_URL`
    in the workspace's own `.env` file (`config::public_url_of`), never from
    the environment of `nucleus broker login`, which the calling session
    sets per command and could point at a copy of the confirmation page.
    `Settings::load` takes `public_urls.nucleus` the same way, so every
    link Nucleus sends (approvals, tasks, work items, the locked-broker
    alert) is the operator's. A session that points `NUCLEUS_WORKSPACE_ROOT`
    at a folder of its own reads its own `.env`, but its notices then go to
    that folder's outbound queue, which no bot drains. No file or value: no
    link.
  - Recording fails closed to the notice (`steps::announce`, review M4):
    when the step cannot be recorded (settings that do not load, a locked
    or unreadable `broker_waits.db`), the background notice is queued at
    once on the workspace's outbound queue, whatever the route (dedup key
    `broker-step:<id>` as usual). When the settings do not load, the
    workspace comes from `NUCLEUS_WORKSPACE_ROOT` directly. When even the
    notice cannot be queued, a background login is ended with an error
    instead of waiting unseen; a chat login goes on, since its session
    tells the operator.
- A task per step checks the held page every 2 s (`login::step_check`):
  the top frame outside the reference's origins ends it as
  `destination_refused`; a code or password field still present keeps
  waiting; otherwise the page moved past the login. The broker then fetches
  the item again (nothing is kept while the step waits; locked or
  unreachable ends the step), refuses a state that holds the password
  (`secret_in_state`), and limits it to the reference's origins (the same
  `hand_over` as a login). The deadline (`operator_step_expired`) and a lock
  (`locked`) end it too. On every end the screencast stops and the browser
  closes; the outcome waits 5 minutes for `login_continue`, which collects it
  once.
- The request restriction and the egress proxy of Part 4 stay on while the
  operator acts: a click that leads to another origin is blocked.
- **No filled password in a frame** (review M3, fix round H1, H2, L5,
  L6). The password must never be readable in a frame for the whole life
  of the live view:
  - **Where it looks.** `scripts::CLEAR_PASSWORDS` runs in the broker's
    isolated world of every frame (`Runtime.callFunctionOn`), which the
    page's scripts cannot reach. It walks the frame's composed tree: the
    document, every open shadow root found while walking, and every closed
    shadow root, which a script cannot reach: the broker finds those with
    `DOM.getDocument` (`depth: -1`, `pierce: true`) per session, resolves
    them into that frame's isolated world (`DOM.resolveNode`) and passes
    them as arguments. Each frame (same-origin, `srcdoc`, out-of-process)
    is checked on its own session; a frame or closed root that cannot be
    reached is an error and fails closed.
  - **What counts as shown** (compared without letter case): an `input` or
    `textarea` value, or a field's `value` attribute, that holds the
    password, or a text field's value that is a prefix of it (a
    `maxlength` field keeps a prefix). A prefix counts from 1 character
    (review round 2 N7: with 4, a page that fills the field one character
    at a time showed the first 3 in frames, and the number of frames before
    the stop told the length), except for a value the operator typed (the
    last trusted `input` event, which only the browser makes, left it),
    which counts from 4 characters so his own typing of a name that starts
    like the password does not end the view; a textarea's default text;
    any other attribute
    that holds it; the document's rendered text (`innerText`) or a shadow
    root's text. Field values and `value` attributes are emptied (the
    attribute too, so `form.reset()` brings back nothing); attributes and
    text cannot be emptied.
  - **Start.** Before the screencast, mode `start` also empties every
    non-empty password field and fires `input` and `change` so a framework
    forgets its copy, then installs a guard in each frame: a mutation
    observer and `input`/`change`/`reset` listeners on every root, a pass
    at the start of every rendered frame (`requestAnimationFrame`), and a
    pass after the page's own animation-frame callbacks and layout, before
    the paint (review round 2 N4). For the last one the guard creates a new
    `ResizeObserver` of the root element in each frame's animation-frame
    callback; the browser delivers its first observation in that frame's
    resize step, which runs after every animation-frame callback. A second
    pass that still finds the password (a field the page fills again at
    once, or text) refuses the live view: the login answers
    `needs_operator` without a step and the page closes.
  - **For the life of the live view.** Every sighting by the guard after
    the start is emptied where it can be and counted. Before
    `CdpLiveView::frame` returns a screencast frame, the broker runs mode
    `check` in every frame (installing the guard in a new frame or
    document), and every 250 ms between frames (a guard that emptied a
    field before the paint produces no new frame). The frame was taken
    before the check; a page that showed the password in a field when it
    was taken either still shows it, or the guard's pass before that paint
    counted it, including a value written in the page's own animation-frame
    callback and removed in the next task (the review's `r2-raf` page sent
    806 frames with the password before this pass existed; now none). Any count above 0, or a check
    that fails twice, stops the live view: the kept frame is dropped, the
    screencast stops, no frame or input is accepted after it, and the step
    ends with `password_shown` (`LiveView::failure`, read by the step's
    watch task). A framework that renders the password again from its own
    state, a late autofill and a re-render after the operator's click all
    end the live view; the operator typing the item's password into the
    live view ends it too.
  - **Where the password is kept.** The live view keeps a zeroizing copy
    of the item's password for these checks and wipes it when the live
    view stops or fails (a lock ends the step and stops it at once). This
    replaces "nothing is kept while the step waits" for the live view only:
    the checks need the value, and refetching the item from the store for
    every frame would put the store on the frame path. The page's guard
    holds it in the isolated world of the broker's own browser, which
    already received it for the fill. The value reaches the browser only
    in zeroed message bytes (`Cdp::send_secret` with `SECRET_SLOT`; the
    fill uses it too, review L5).
  - **Not covered.** A page that sets out to show the password can still
    do so; the guard limits what an ordinary page shows. A field value
    written after the guard's last pass before the paint is in that frame,
    and the broker's check after the frame does not see it once removed:
    a page does this with its own `ResizeObserver` created after the
    guard's in the same frame, and it can repeat it in every frame, so the
    password can be in every frame, not one. The same class: a password
    drawn into a canvas or an image, put into a stylesheet's `content`
    (a `<style>` element or CSSOM `insertRule`), or written in reverse
    order with `unicode-bidi: bidi-override` (the DOM text does not hold
    the password, the painted text does) is not read. A page that does
    any of this already holds the password (the broker filled it), so it
    can also send it anywhere; the live view is not a defense against such
    a page.
  The Mac check of the first round found that the first version selected
  fields by `type="password"` only (`real_browser_live_view_empties_a_shown_password`).
- **The step ends at once for frames and input** (review M4). Each step has
  an `ended` flag, set by a lock (before it answers), by the watch task as
  soon as `step_check` returns anything but "waiting" (before the state is
  checked and the browser closes), and read with the deadline by every
  frame and input request. Input is accepted only while the top frame is
  still on the held page (same origin and path; a wrong code that reloads
  the code page keeps it open): once the page navigated (to the account
  home, or to another code page of the permitted origins), `step_input`
  answers `step_ended`. Each input batch is checked once before it is sent,
  so the Enter that submits the code is delivered whole.
- **Done means moved on** (review L2): `step_check` ends the step only when
  the top frame left the held page *and* shows no code or password field.
  A page that only lost its fields keeps waiting. **Not covered:** a click
  on the site's logo or "cancel" that leads to another page without login
  fields still ends the step, with the cookies of a session that is not
  logged in.
- At most 2 steps: the count and the insert happen under one lock (review
  L1). Before the first frame, clicks are bounded by the 1280 × 800
  viewport the live view sets (review L5).
- **CDP.** `live_view` sets the page's viewport to 1280 × 800
  (`Emulation.setDeviceMetricsOverride`) and starts `Page.startScreencast`
  (JPEG, quality 70) on the main page's session. The guard keeps the newest
  `Page.screencastFrame` of that session only, acknowledges each one, and
  wakes waiting readers. Input is sent on the main page's session only, as
  `Input.dispatchMouseEvent`, `Input.dispatchKeyEvent` (with the Windows
  key code for named keys, letters and digits; Enter types `\r`) and
  `Input.insertText`.
- **Input bounds** (`InputEvent::check`, in the broker and again in the
  route): at most 64 events; mouse `move|down|up|wheel`, coordinates 0–8192
  and inside the last frame's viewport, buttons `left|middle|right|none`, at
  most 3 clicks; keys `down|up` with names of at most 32 characters and no
  control characters, text of at most 4; text events of at most 256
  characters without control characters; modifiers 0–15; unknown fields
  refused.
- **Nothing of it reaches the workspace user.** The steps, frames and input
  verbs answer only the dashboard's own OS user; any process of the
  workspace user gets `not_allowed` at the broker, and `not_through_proxy`
  or a confirmation refusal at a dashboard. A session learns only that a
  login waits (the step id, which grants nothing).
- The "what needs you" operator-step line points to the logins page; the
  locked-broker line says to unlock in a terminal of the operator's
  account.

### Tests

| What | Test |
|---|---|
| Live view flow (fake CDP peer, real driver) | `live_tests::the_operator_finishes_a_second_step_in_the_live_view`: the login stops at the code page with a step; the dashboard lists it, receives a frame of the code page (and none when nothing is newer), types the code and Enter; every input goes to the main page's session as CDP input; the code is posted to the permitted site; the waiting client receives only the reference's cookies; frames are acknowledged, the screencast stops and the browser closes; the ended step answers `step_ended` and cannot be collected twice |
| Only the dashboard user | `only_the_registered_dashboard_reaches_the_live_view`: a session, a session running the dashboard's executable, a detached workspace-user process running it, the dashboard user under a claude ancestor or with another executable, and the operator's own user are refused for steps, frames and input; without `[dashboard]` the dashboard's uid is unknown; an executable the dashboard user owns is refused |
| H2 | `a_detached_workspace_process_gets_no_dashboard_verb` (lock, unlock, steps, frames, input: all refused, no guess counted, no input sent); `allowlist::tests::parses_and_validates` (`[dashboard]` as the workspace user, the operator or root refused; `unlock` defaults to false) |
| Default and switch | `the_dashboard_unlock_is_off_by_default` (status says `dashboard` but not `dashboard_unlock`; the unlock is refused untried; the terminal unlocks; the workspace user's status has neither); `the_dashboard_unlocks_and_locks_when_its_unlock_is_on` |
| Back-off, M6 | `dashboard_failures_never_block_the_terminal_and_no_unlock_while_unlocked` |
| M3 | `the_live_view_never_shows_the_filled_password` (single-page login with a code field under the filled password field and "show password" on: no frame holds the password; a page that refills it gets no step and closes) |
| M4 | `a_lock_closes_frames_and_input_at_once` (with a 30 s poll: refused right after the lock answers); `input_stops_when_the_page_leaves_the_held_login_page` (the logged-in page before the check runs; another code page of the origins: the step waits, input is refused) |
| Input bounds | `out_of_bounds_input_reaches_nothing` (each bound, a point outside the viewport, unknown fields) |
| Step ends | `a_step_ends_on_lock_and_on_expiry`, `a_step_that_leaves_the_origins_hands_nothing_over` |
| Failed-unlock item | `alert::tests::failed_unlocks_open_the_item_and_alert_once` |
| Operator-step routing | `steps::tests::*`: a background step reaches WhatsApp at once and once; a chat step only after the chat minutes (and the setting decides them); a chat step reaches WhatsApp while it lives for settings 1, 15 and 60; a step that ended in time, or whose client died, never does; without the bot's queue the notice waits for a tick that has it; the link comes from the workspace's `.env`, not the caller's `NUCLEUS_PUBLIC_URL`; a step whose recording fails is announced at once; the session text and the notices (no reference in a notice) |
| M1 policy | `local_peer::tests::only_another_device_through_the_proxy_passes` (direct connection, another uid on the socket, no or unreadable forwarded client, this machine's tailnet, loopback, v4-mapped and v6 addresses, a forged earlier entry: refused) |
| M5 | `client::tests::the_request_line_never_reallocates` |
| Routes | dashboard `handlers::broker::tests::covered_routes_refuse_without_the_confirmation`; `covered_routes_refuse_what_did_not_come_from_another_device_through_the_proxy` (the production check: loopback TCP, uid 501 on the socket, forwarded from this machine, every local address, no forwarded client: 403 and nothing sent); `the_proxy_socket_reports_its_peer_uid` (a real Unix socket served with `ProxyPeer`: the peer uid decides); `the_unlock_flow_sends_the_password_once_and_never_echoes_it` (also: unlock off, or a dashboard the broker does not accept, refused before the body is read, only `status` sent); `the_live_view_flow`; `the_socket_broker_sends_nothing_to_a_socket_that_is_not_the_brokers` |
| Page helpers | `web/src/lib/liveView.test.ts` (pointer mapping with letterbox, keys, modifiers, paste, batches) |
| Real Chrome | `chrome::real_tests::real_browser_live_view_finishes_a_second_step` (`#[ignore]`, fails without `NUCLEUS_TEST_CHROME`) |

| Real Chrome, M3 | `chrome::real_tests::real_browser_live_view_empties_a_shown_password` (the server writes the password back into the code page's field and a script switches it to `type="text"`: the live view empties it, the code is posted with an empty password field), `real_browser_refuses_a_live_view_whose_text_shows_the_password` (`#[ignore]`, run on the Mac) |
| Real Chrome, H1, H2 (fix round) | `real_browser_live_view_empties_shadow_root_fields` (password and shown fields in an open and a closed shadow root: all four empty, the live view stays up), `real_browser_refuses_a_live_view_whose_shadow_text_shows_the_password`, `real_browser_live_view_stops_on_a_rerender_that_shows_the_password` (the page renders the password from its state on the operator's click: no frame after it, input refused, `failure` set), `real_browser_live_view_survives_a_form_reset` (the server wrote the password into the `value` attribute; the click resets the form: the field stays empty), `real_browser_live_view_stops_on_a_late_autofill` (the field is filled 4 s after the load without events: the live view stops). All five fail with the first-round script. |
| H2 (fake) | `live_tests::the_live_view_stops_when_the_page_shows_the_password_again` (the page writes the password back on the operator's input: no frame shows it, the screencast stops, input answers `step_ended`, the step ends with `password_shown`); fails without the check before each frame |
| L5 | `chrome::cdp::tests::a_secret_is_written_only_into_the_message_bytes` |
| macOS peer path | `peer::tests::macos_peer_of_another_process_on_a_scratch_socket` (`nc` connects to a scratch socket; the server side reads its uid with `getpeereid`, its pid with `LOCAL_PEERPID`, and its chain with `proc_pidinfo`/`proc_pidpath` up to launchd, the test process as its parent; an exited peer reads as an incomplete chain) |

Run on this Mac (macOS, Chrome stable) on 2026-11-11: the real-Chrome
tests (13 after the fix round), the macOS peer test, `socket_round_trip_with_peer_credentials`, the
dashboard's `the_proxy_socket_reports_its_peer_uid` and the cleanup's
`lsof` check (`open_store_files_and_agent_processes_are_found`) pass. The
broker has no `lsof` path any more (the loopback resolver that used it was
removed in the Part 7 review); its macOS peer path is the one tested above.

Not tested here: the page against a real broker, the dashboard started as
its own OS user behind a real Caddy (the proxy check and the Unix-socket
wiring are tested with synthetic peers; the deployment scripts are in
"Logins dashboard deployment"), the page-directory check at start and
`harden()` in the dashboard. The MAX_STEPS race (L1) has no test.

## "What needs you" items (ADR-046, integration 2026-11-11)

`needs_you::sources::BrokerLogins` reports two kinds of `login` line:

- each open row of `memory/broker_waits.db` (`alert::open_waits`, Part 5):
  `login #<row> · the login broker is locked and refused N requests since
  it was locked → unlock it on the logins page, or with nucleus broker
  unlock …`, with the row's `opened_at` as its time and
  `/logins?wait=<row>` as its route; a row with failed unlocks names them
  instead (Part 7). The row number is the same item the WhatsApp
  alert announced; the minute tick keeps `waiting` current and closes the
  row on an unlock. No store: no line, and the read creates none. The
  source no longer asks the broker's socket itself: the store is the one
  record, so the list and the alert always agree.
- the last `nucleus broker login` stopped at `needs_operator` and no login
  succeeded since: the login client records the time in chore state
  (`broker:operator-step`) and clears it on a success. This line is
  unnumbered and names no reference; it points to the logins page, where
  the operator finishes the step in the live view (Part 7), or logs in with
  `tools/playwright-auth`.

Test: `needs_you::sources::connected_tests::logins_that_need_the_operator_are_listed`
(drives `alert::observe` through a locked period with waiting consumers, an
operator step, the unlock and the success).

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
- The live view, the dashboard lock and the optional dashboard unlock
  (Part 7) need a **fifth** OS user, the logins dashboard, and `[dashboard]`
  with its uid. `tools/broker/deploy-logins-dashboard.sh` deploys it ("Logins
  dashboard deployment" below). The workspace user's dashboard
  (`tools/launchd/nucleus-dashboard.plist.example`, `target/release/nucleus`)
  stays as it is and never becomes a broker dashboard (review L4).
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

## Logins dashboard deployment

The dashboard of its own OS user (Part 7) is deployed by
`tools/broker/deploy-logins-dashboard.sh` with the templates next to it
(`tools/broker/README.md`). The script is a dry run unless `--apply` (which
needs root); `--render DIR` writes the rendered files only. It never edits
the broker's allowlist or the proxy's configuration: it prints both.

**Logins mode of the dashboard.** With `NUCLEUS_DASHBOARD_PROXY_SOCKET`
set, `nucleus dashboard` runs `run_logins` and nothing else:

- it hardens itself (`broker::harden`), requires
  `NUCLEUS_DASHBOARD_WEB_DIST` (no default) and refuses to start unless that
  directory, every file in it and every directory above it belong to root or
  to its own user and are not writable by group or others;
- it reads only `[approvals]` from `$NUCLEUS_WORKSPACE_ROOT/nucleus.toml`,
  strictly (`config::load_approvals_strict`: an unreadable or invalid file is
  an error, the seal overlay applies), and refuses to start unless
  `[approvals.dashboard] confirmation = "totp"`. The full settings (Discord,
  Claude, the vault, …) are not loaded and need not exist;
- it mounts only `/api/health`, `/broker/api/*` and the page
  (`logins_router`): no chat session, work interpreter, skills, vault or
  database surface;
- it listens only on the proxy socket (mode 0600), not on a TCP port;
- a failed unlock opens no item and queues no alert from this process, and a
  code lockout queues no notice: this user cannot write the workspace's
  databases. The workspace's minute tick reads the broker's
  `failed_in_episode` and opens the item and the alert within a minute.

`nucleus approvals totp-setup` and `totp-unlock` read only `[approvals]`
too (`NUCLEUS_WORKSPACE_ROOT`, strict read), so they run for the logins
dashboard's configuration. The step link (`nucleus broker login`'s text for
the session and the WhatsApp notice of the step) uses
`NUCLEUS_LOGINS_PUBLIC_URL` when it is set, else `NUCLEUS_PUBLIC_URL`, both
read from the workspace's `.env` (`config::logins_url_of`), never from the
environment of the calling process (review H2).

**What the script does** (steps `check user dirs web config totp daemon
caddy allowlist`, and `uninstall` when named):

| Step | macOS | Linux |
|---|---|---|
| check (read-only) | the root-owned binary and every directory above it; the built page; the parent of the page copy; the broker clients group; the user is not root or the caller | same |
| user (skipped when it exists) | `dscl` group and user (`--uid`, `--gid` required and checked free), shell `/usr/bin/false`, hidden, home = the state folder, added to `_nucleus-broker-clients` | `groupadd --system`, `useradd --system` with the clients group, `nologin` |
| dirs | `/etc/nucleus-logins-dashboard` root 0755; `/var/db/nucleus-logins-dashboard` and its `run/`, `totp/`, `tier2/` owned by the user, 0700 | state under `/var/lib/…` |
| web | a root-owned copy of `nucleus-dashboard/web/dist` at `/usr/local/share/nucleus/logins-dashboard-web` (copied beside it, then renamed into place) | same |
| config | `nucleus.toml` from `logins-dashboard.toml.example`: `confirmation = "totp"`, the secret at `<state>/totp/operator-totp`, `secure_cookie = true`; root 0644 | same |
| totp (skipped when the secret exists) | `nucleus approvals totp-setup` as the user, in the configuration folder; prints the URI for a new authenticator entry | same |
| daemon | `logins-dashboard.plist.example` → `/Library/LaunchDaemons/<prefix>.nucleus-logins-dashboard.plist` (root 0644, `UserName`, `InitGroups`, umask 077, `KeepAlive`), `plutil -lint`, `launchctl bootstrap system` | `logins-dashboard.service.example` → `/etc/systemd/system/` (`User=`, `SupplementaryGroups=` the clients group, `LimitCORE=0`, `NoNewPrivileges`), `systemctl enable --now` |
| caddy (printed) | the site: `reverse_proxy unix/<state>/run/proxy.sock`, no `trusted_proxies`; `tools/caddy/install.sh` writes it when `NUCLEUS_LOGINS_PUBLIC_URL` is set | the socket path from `NUCLEUS_LOGINS_DASHBOARD_SOCKET` |
| allowlist (printed) | `[dashboard] uid`, `executable`, `# unlock = true` | same |

**Ownership and deletes** (fix round M6, L1; the ADR-041 delete rule).
Every folder the script creates (the configuration folder, the state
folder, the page copy) gets a marker file,
`.deployed-by-nucleus-logins-dashboard`, and every path it installs (the
configuration folder, the page copy, the daemon file) is recorded in a
root-owned manifest at a fixed path (`--manifest`, default
`/var/db/nucleus-logins-dashboard.deployed` on macOS,
`/var/lib/nucleus-logins-dashboard.deployed` on Linux). The script:

- never deletes, replaces, re-owns or changes the mode of an existing
  folder without the marker: `--state-dir /var/db` or `--config-dir
  /etc/nucleus-broker` is refused by the check step, before any change;
  an existing marked folder must still have its owner and mode;
- never overwrites a daemon file that is not this dashboard's;
- lists every delete and overwrite first, in the dry run and before it
  runs: the path, its entry count and its first 20 entries (`find -maxdepth
  2`);
- `uninstall` removes only the paths the manifest names, each still
  holding its marker (the daemon file must name the dashboard), then the
  manifest; the `--config-dir` and `--web-dist` options do not decide what
  it removes; without a manifest it removes nothing;
- refuses an existing `--user` that it did not create: the user it creates
  has the full name "Nucleus logins dashboard" (macOS `RealName`, Linux
  GECOS), and any other existing user (`nobody`, `_www`) is refused, since
  every process of a shared user could read the TOTP secret and open the
  socket;
- never follows a symbolic link or changes the owner of a path the
  dashboard user controls (review round 2 N2). The state folder belongs to
  that user, who can replace `run`, `totp` or `tier2` with a link, and
  `install -d -o USER` on a link changes the owner and mode of its target,
  so a compromised dashboard could have had root give it
  `/Library/LaunchDaemons`. Now each of the three is checked without
  following links (`stat` without `-L`): a link, a non-folder, another
  owner or a mode other than 0700 is a problem and nothing is changed; an
  existing correct one is kept; a missing one is created by the user
  itself (`sudo -u USER mkdir -m 0700`), so the kernel allows only what
  that user may do and `mkdir` does not follow a link that appears after
  the check. A new state folder is created root-owned, gets its marker,
  and only then is given to the user (`chown -h`). The check step requires
  every existing folder above the state folder and the log folder to be
  root's and not writable by others. On macOS launchd opens the daemon's
  log, so the log is no longer in the state folder: it is
  `--log-dir/dashboard.log` (default `/var/log/nucleus-logins-dashboard`),
  a root-owned marked folder recorded in the manifest, with the log file
  created empty for the user; the user cannot replace the file with a link
  in a folder it cannot write.

**A node keeps the logins site** (ADR-047). After the move the Mac is a
node, and a node's Caddy is removed unless a site still needs it. Browser
logins are a Mac capability, so `tools/caddy/install.sh` counts the logins
dashboard as such a site. It reads `NUCLEUS_MACHINE_ROLE` from `.env` or
the environment (the ADR-047 branch's names): `control` or empty serves the
dashboard site (`SERVE_DASHBOARD=1`); `node` does not (`SERVE_DASHBOARD=0`)
and then needs no `NUCLEUS_PUBLIC_URL`; any other value exits 2. On a node:

- with `NUCLEUS_LOGINS_PUBLIC_URL` set, the Caddyfile starts with a comment
  line and holds only the logins site (and the
  `NUCLEUS_EXTRA_TAILNET_SERVICES` sites); the script exits 0;
- with neither the logins URL nor extra services, it writes no Caddyfile,
  deletes an existing one (its content listed first) and exits 3, which
  `tools/launchd/install.sh` on the ADR-047 branch reads as "remove this
  machine's Caddy". On this branch `tools/launchd/install.sh` prints the
  `launchctl bootout` and `rm` commands for the Caddy LaunchDaemon on exit
  3 instead of reporting a failed generation (review round 2 N6).

Review round 2 N6 made the script follow the ADR-041 rules for writes and
deletes: `--dry-run` prints the Caddyfile it would write (or the one it
would delete, with its content) and names the plist it would write (its
content holds the Cloudflare token and is not printed), and changes
nothing. Every check runs before a file is built (a relative socket path, a
logins host equal to the dashboard host or to an extra service's host,
which Caddy refuses as two sites for one host); both files are built as
`.new` and moved into place only after the whole run succeeded, so a failed
run leaves the old Caddyfile with its logins site. A URL that is set but has
no host (`https://`) exits 2 instead of counting as "no site", which would
have deleted the Caddyfile. The role comes from the environment or `.env`:
`.env` is sourced after the environment, so an empty value there used to
replace `node`; now the non-empty one is used, and two different non-empty
values exit 2. `NUCLEUS_MACHINE_ROLE` is in `.env.example`.

Tests: `tools/tests/test-caddy-install.sh` (5 cases, the installer copied
into a scratch workspace with a stand-in `tailscale`: control with both
sites; node with the logins URL; node with extra services only; node with
nothing to serve (listed, deleted, exit 3); another role value refused).
The four role cases fail with the first-round script. Review round 2 adds
six (11 in all): the dry run of a delete and of a write changes nothing and
lists both; a failed run keeps the old Caddyfile; a URL without a host, and
a logins host equal to the dashboard host, are refused with no change; an
empty role in `.env` does not replace the environment's, and two different
roles are refused.

**The proxy's user** (fix round L8). The socket is mode 0600 in the state
folder (the dashboard user, 0700), so only root can connect to it as the
proxy; `--proxy-uids` names the uids the dashboard accepts and does not
open the folder. Caddy runs as root from its LaunchDaemon on macOS. On
Linux the distribution's package runs Caddy as `caddy`, which cannot
connect: run that proxy as root there.

The socket is in the state folder, not under `/var/run`, which macOS clears
at boot and a non-root job cannot recreate. The daemon's environment sets
`HOME` to the state folder, `NUCLEUS_WORKSPACE_ROOT` to the configuration
folder, `NUCLEUS_DASHBOARD_PROXY_UIDS` (`--proxy-uids`, default `0`) and
`NUCLEUS_BROKER_SOCKET`. With `--apply` the check step runs first and any
problem stops the script before a change. Every value that reaches a command
or a file is checked first (names, absolute paths without spaces, quotes or
`..`, numeric ids, the label prefix).

**Verified on this Mac (nothing installed):** the dry run and `--render`
(also under `/bin/bash` 3.2), `plutil -lint` of the rendered plist, and the
logins mode itself: the debug binary started as the operator's own user
with a scratch configuration (`[approvals]` only), a scratch page and a
scratch socket served `/api/health`, the page and `/broker/api/state`,
answered `no such API route` for `/chat/api/…`, listened on no TCP port,
created the socket with mode 0600, and refused `POST /broker/api/lock` with
`not_through_proxy` (the peer uid was not the proxy's).

**Not verified:** a real `--apply` (user creation, the LaunchDaemon, Caddy
on the socket, the broker accepting the uid), and the `totp` step through
`sudo` (`approvals totp-setup` requires a terminal origin; this was not run
from a session).

Tests: `nucleus-dashboard` `logins_tests::the_logins_dashboard_serves_only_its_routes`
(fix round: also `POST /broker/api/lock` without `ProxyPeer` connection
information answers 403 `not_through_proxy`),
`config::approvals_strict_tests::*` (the strict read; the template reads as
`totp`), `tools/tests/test-deploy-logins-dashboard.sh` (10 cases: render on
both platforms with no placeholder left and the plist linted, the dry run
prints the plan and creates nothing, one step, `--apply` needs root, unsafe
values refused (a path with a space now passed as one argument); fix round:
existing folders without the marker are refused and not re-owned, a marked
page copy is listed with its entries before it is replaced, uninstall
removes only what the manifest names and refuses an unmarked path in it,
an existing shared user is refused). The four new cases fail with the
first-round script. Review round 2 N2 adds four cases (14 in all): a link,
a wrong mode and a file in the state folder are refused with no change
planned there and the link target unchanged; existing user folders are
kept and missing ones are made by the user; a new state folder is root's
until its marker is written; the check step refuses a parent that is not
root's.

## Residuals

- **The dashboard path (Part 7).** By default nothing of the master
  password goes near the workspace user: it is typed only in a terminal of
  the operator's own account. The broker accepts as its dashboard only a
  dashboard of its own OS user; no workspace-user process (a session, a
  detached `tmux` window, a reminder condition, an injected library in a
  workspace-user process) can lock, unlock, guess, watch a step or type
  into it (review H2). The routes are served only to another device through
  the tailnet proxy (review M1). What remains: the logins dashboard user,
  root and the proxy are trusted; a compromised tailnet device with the
  operator's confirmation cookie can use the live view and the lock; with
  `unlock = true`, the master password is typed into that dashboard's page
  (served from a root-owned directory, hardened process), so that page is
  a second place where it can be captured, outside the workspace user's
  reach.
- The site's own page may keep the filled password in its script state and
  show it again after the broker emptied the field; the live view then
  stops and the step ends (fix round H2). A value written in the page's own
  animation-frame callback is found by the pass before the paint (review
  round 2 N4); a page that writes after that pass, or draws the password
  in a canvas, a stylesheet or reversed text, is not detected (see Part 7,
  "Not covered").

- The value verb no longer has the same-user residual of ADR-028 §2 and
  ADR-045 Consequences: no process of the workspace user can receive a
  value. What remains is
  root, the consumer user and the broker user, which are outside the threat
  model of a session.
- The broker identifies the caller by the pid of the socket's peer
  credentials; the chain is read twice to detect a reused pid, and the
  process table must give that pid the socket's peer uid in both reads
  (fix round L7, `peer::read_chain_as`). A pid reused by a process of the
  same user before the first read is still detected only as a changed
  chain; the audit token (`LOCAL_PEERTOKEN`, pid version) is not read. A process
  that passes its connected socket to another process of the same uid and
  exits is within that uid's rights, so this matters only inside the
  consumer user and the operator's account.
- A login session can request a login for any allowed reference and then
  act on the site as the operator (ADR-045 Consequences); the binding limits
  which sites, not what is done there.
- The scan reads the stores listed above; the places in `not_scanned` hold
  copies it does not read. "None remains in transcripts or the index" after
  the cleanup holds for the scanned stores only.
- The broker's egress proxy listens on the loopback interface; any local
  process can use it during a login, but only to reach the permitted
  origins it could reach anyway.
- The redaction replaces files by rename and vacuums databases; earlier
  disk blocks, backups (ADR-039) and snapshots keep the old text until they
  are rotated out.
- The broker's browser runs the site's own scripts with the password typed
  into the site's own form: a compromised permitted site gets the password.
  The binding limits where the password goes, not what the permitted
  origin does with it.

## Verification (ADR-045) — what this change tests

| ADR-045 item | Test |
|---|---|
| Destination binding (real driver) | `broker::chrome::tests::destination_binding_on_the_real_driver` (HTTP redirect, script redirect, form posting elsewhere, destination rewritten after the fill, 307 from the permitted endpoint, form in a same-process and an out-of-process frame of another origin: refused, nothing typed into another origin, no request sent outside, every target armed before it ran); `requests_fail_closed_until_the_restriction_is_set`; `a_page_script_cannot_send_the_password_out`; `the_fill_refuses_a_frame_that_moved_after_the_check`; `a_target_whose_interception_fails_never_runs`; `workers_are_armed_and_other_targets_stay_paused`; `proxy::tests::only_connect_to_a_permitted_origin_passes`, `idle_clients_time_out_and_connections_are_capped`. Real Chrome: `chrome::real_tests::*` (ignored here, run on the Mac with `--ignored`) |
| Destination binding | `broker::testing::tests::destination_binding_refuses_and_sends_nothing_outside`: redirect at entry, form in a frame of another origin, a permitted frame inside a frame of another origin, a form that posts to another origin (nothing typed), a script that changes the form's destination after the fill (nothing sent), a 307 from the permitted endpoint (the hop is blocked before it is sent); no request with or without the password leaves for another origin; a request with a URL or origin field is refused. `a_page_script_cannot_send_the_password_out`. Both fail with the old order (fill, submit, check afterwards). |
| Value verb refusal | `value_verb_serves_only_the_consumer_user`: the consumer user's launchd job passes; the workspace user running the registered executable from launchd, a tmux window or a reminder condition, the operator, another uid, the consumer under a claude or node ancestor, an unregistered executable, an incomplete chain, and a registered executable owned by the workspace user are refused. `allowlist::tests::*` (consumer uid never a client or the operator; ancestors of a protected file). |
| Collections | `collections_limit_what_a_machine_fetches`; adapter: `vaultwarden::tests::the_server_limits_collections_and_the_adapter_organizations` (another organization, the account's own item and a non-id are refused by the adapter; an item not shared to the collection is the server's 404, which the fake models, so the collection limit itself is the server's) |
| Nothing on disk | `hardening_sets_no_core_dumps` (runs `harden()` in a child process: core limit 0 soft and hard, not dumpable on Linux). `socket_round_trip_with_peer_credentials` shows only the socket in the socket's directory with the fake store and browser; the real store and browser are not built and need their own check. |
| Outage | `unreachable_store_refuses_everything`; adapter: `vaultwarden::tests::wrong_password_wrong_org_and_outage` |
| Store adapter | `vaultwarden::tests::unlocks_fetches_by_reference_and_never_sends_the_master_password` (request bodies and headers: each fetch hits the server, the master password is never sent; what stays in memory is not observable here), `an_expiring_token_is_renewed_with_the_refresh_token`, `the_broker_runs_on_the_adapter`, `the_store_section_is_validated`, `a_prelogin_downgrade_is_refused_before_the_hash_is_sent`, `an_oversized_answer_is_refused`; `vaultwarden::crypto::tests::*` (`kdf_pin_refuses_weaker_or_other_answers`); `allowlist::tests::store_needs_a_kdf_pin` |
| Dashboard confirmation | dashboard `handlers::broker::tests::covered_routes_refuse_without_the_confirmation`, `covered_routes_refuse_what_did_not_come_from_another_device_through_the_proxy` (Part 7) |
| Operator step | `live_tests::*` (Part 7); real Chrome: `real_browser_live_view_finishes_a_second_step` |
| Locked start: item and alert | `broker::alert::tests::one_item_and_one_alert_per_locked_period` (one row and one DM alert per locked period, closed on unlock, new on a new period), `without_whatsapp_the_item_is_still_listed_and_alerted_later`, `the_broker_reports_its_locked_period` |
| Locked start | `starts_locked_and_the_operator_unlocks` (refusal while locked, counters, the workspace user and sessions cannot unlock or lock, login only for clients); `failed_unlocks_back_off_and_the_back_off_grows`; `the_unlock_client_sends_nothing_to_a_socket_that_is_not_the_brokers` |
| No value in context | `login_hands_back_only_storage_state_for_the_reference_origins` (exact cookie and origin lists with other sites and subdomains present in the context); `store_and_browser_errors_reach_the_caller_as_codes_only`; `storage_state::tests::finds_the_password_in_any_common_encoding`, `chrome::tests::a_site_that_stores_the_password_hands_back_nothing` (review M1) |
| Cleanup: redaction | `credential_scan::redact::tests::removes_marked_values_from_transcripts_index_and_databases` (raw bytes of every store file, FTS terms and WAL included; changed lines differ only where the value was; not_secret left; unimportant left in the vault; a new scan finds none), `important_values_leave_the_vault_only_when_asked`, `refuses_without_a_complete_marks_file_and_writes_nothing` (no file, template, another scan, another key: every file byte-identical), `a_file_that_changed_meanwhile_is_not_replaced`, `an_mtime_or_inode_change_alone_is_a_change`, `the_check_after_the_writes_searches_with_the_original_list` (review M3: fails with a check that rescans), `a_database_in_use_fails_the_redaction` (review M4: fails with checkpoint results ignored), `open_store_files_and_agent_processes_are_found`, `a_held_transcript_is_seen_through_proc` (review M5), `json_tokens_keep_the_rest_of_the_line` |
| Cleanup | `credential_scan::scan::tests::*` (every store kind, `.env` values named, promotion, auto reasons and tiers, public repository, JSON keys, scan ids, no store modified); `detect::tests::*` (whole tokens, no merged ranges, labels); `cleanup::tests::*` (refusal without complete marks, dry-run plan across stores, `not_secret` left everywhere, another key or other stores refused) |

Not tested here: hostile page scripts against a real browser (written in
`chrome::real_tests`, needs Chrome: run on the Mac), the adapter against a
real Vaultwarden (never contacted by design; first check on the operator's
server after Gate −1), the route decision of a real
`nucleus broker login` from an interactive session (the process-tree
detection is the approvals hook's, tested there; the routing is tested with
each route given), the passkey fallback, and the "what needs you" page itself
(ADR-046 branch). The operator step's live view is tested in Part 7.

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
| M6 noise | D1 promotion rule, D2 whole tokens, D3 no merged ranges; G1 `env:` names and older values, G2 labels, G3 tiers; A1–A4 auto reasons with counts; `secrets show` | `label_only_values_are_not_promoted`, `label_only_session_text_is_review_and_decisions_are_ordered`, `detect::tests::{values_are_trimmed_of_quotes_and_trailing_punctuation, code_values_are_rejected, placeholders_and_examples_are_rejected, credentials_are_not_taken_for_code, labeled_hits_are_trimmed_and_code_dropped}`, `literals_match_only_as_whole_tokens`, `overlapping_different_ranges_stay_separate`, `env_values_are_found_and_named`, `auto_classification_and_tiers`, `public_repo_values`, `detect::tests::labels` |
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

## Review fixes, part 3

Review of the adapter, the browser, the alert and the redaction.

| Finding | Change | Test |
|---|---|---|
| M1 password in the returned storage state | the whole context state is searched for the password in common encodings before anything is handed over; `secret_in_state` | `finds_the_password_in_any_common_encoding`, `a_site_that_stores_the_password_hands_back_nothing`; real Chrome: `real_browser_refuses_a_state_that_holds_the_password` |
| M2 server-chosen KDF | required `[store]` KDF pin (kind and minimums); weaker or other answers refused before deriving; PBKDF2 floor 600 000 | `kdf_pin_refuses_weaker_or_other_answers`, `kdf_bounds`, `store_needs_a_kdf_pin`, `a_prelogin_downgrade_is_refused_before_the_hash_is_sent` (no token request after a downgrade) |
| M3 check rebuilt from redacted stores | check with the pre-write detector; `remaining_at` names the places | `the_check_after_the_writes_searches_with_the_original_list` |
| M4 checkpoint results ignored | result rows checked, retried, WAL empty at the end, a checkpoint before the transaction; "in use" otherwise | `a_database_in_use_fails_the_redaction` |
| M5 `--bots-stopped` only a promise | `require_quiet`: open store files, `claude`/`codex` processes, `nucleus*` tmux sessions | `open_store_files_and_agent_processes_are_found`, `a_held_transcript_is_seen_through_proc` |
| L1 Chrome outlives a dropped context | `Drop for CdpContext` runs the close hook | — (needs a real browser) |
| L2 descriptor hygiene | `pipe2(O_CLOEXEC)` on Linux; a lock around pipe creation and spawn; `dup2` copies closed | — |
| L3 targets run unarmed | workers get auto-attach; other types stay paused; a failed arm never runs | `workers_are_armed_and_other_targets_stay_paused`, `a_target_whose_interception_fails_never_runs` |
| L4 downloads | denied for the context | — (real Chrome) |
| L5 unzeroed copies | `argon2` built with `zeroize`; store answers read chunk by chunk into a zeroed buffer, each chunk zeroed when not shared. **Not changed:** the CDP fill argument (a `serde_json::Value` copy), `Token`'s plain `String` fields and the copy in `access_token.clone()`, cookie values in the state | — (memory) |
| L6 unbounded store answers | 64 KiB / 1 MiB limits | `an_oversized_answer_is_refused` |
| L7 `ca_file` adds a root | with `ca_file`, built-in roots are off | — |
| L8 proxy without limits | 5 s head timeout, 64 connections | `idle_clients_time_out_and_connections_are_capped` |
| L9 parse mismatches | partly: a skipped non-UTF-8 file now shows in `remaining_at` and fails the run; such files are still not rewritten, and the `IgnoredAny`/`Value` parse difference is unchanged | `the_check_after_the_writes_searches_with_the_original_list` |
| L10 `replace_file` details | random temporary name, directory fsync. **Not changed:** the window between the check and the rename (narrowed by M5), owner and xattrs | `an_mtime_or_inode_change_alone_is_a_change` |
| L11 direct writes to every `memory/*.db` | **not changed**: JSON in TEXT cells is redacted as text, and `vault_index.db` keeps disagreeing with the vault for unimportant values until the note changes or the vault is reindexed | — |
| L12 alert per restart | **not changed**: a rate limit must still let a new period after an unlock alert at once, which needs the store to record unlocks; the minute tick's `status` audit line also stays | — |
| T1 real-Chrome tests report ok | `#[ignore]`, fail without `NUCLEUS_TEST_CHROME`, one exact failure per case, loading srcdoc and data frames | run on the Mac |
| T2 page functions never executed | the fake applies the scripts' own checks only when their text has them (a tripwire); the JavaScript itself is checked by real Chrome only | `the_fill_refuses_a_frame_that_moved_after_the_check`, `destination_binding_on_the_real_driver` (`action-after-fill`: no request at all) |
| T3 names overclaim | renamed; the collection limit described as the server's | — |
| T4 untested fail-closed claims | failing `Fetch.enable`, workers and unknown target types, storage holding the password, prelogin downgrade | as above |
| T5 redaction fixture | a value whose labeled copies are all removed, a concurrent reader, mtime-only and inode-only changes | as above; a writer holding a file open is covered by `require_quiet`, not by the per-file check |

## Review fixes, Part 7

Review of the dashboard unlock, the failed-unlock item and the live login
view. Applied default: dashboard unlock off, unlock in a terminal of the
operator's OS user, live view only from a dashboard of its own OS user
(see "The dashboard as a broker caller" for how to switch).

| Finding | Change | Test |
|---|---|---|
| H1 password typed into a page the workspace user can rewrite | dashboard unlock off by default (`[dashboard] unlock`); the unlock route refuses before reading the body unless the broker allows this dashboard to unlock; a dashboard with the proxy socket refuses to start unless its page directory is protected | `the_dashboard_unlock_is_off_by_default`, `the_unlock_flow_sends_the_password_once_and_never_echoes_it` |
| H2 any workspace-user process passes `dashboard_only` | `[dashboard]` uid must be its own OS user (not a client, the operator, root or a consumer); `status` per caller; separate dashboard back-off; `broker lock` checks the socket owner | `a_detached_workspace_process_gets_no_dashboard_verb`, `dashboard_failures_never_block_the_terminal_and_no_unlock_while_unlocked`, `allowlist::tests::parses_and_validates` |
| M1 peer check bypassed through Caddy | broker routes only on the proxy Unix socket: peer uid a proxy uid, forwarded client not this machine; the loopback ancestry check removed | `only_another_device_through_the_proxy_passes`, `covered_routes_refuse_what_did_not_come_from_another_device_through_the_proxy`, `the_proxy_socket_reports_its_peer_uid` |
| M2 macOS resolver fails open | the resolver is removed (decisions rest on the socket's peer uid) | as M1 |
| M3 filled password in a frame | password fields emptied before the live view; a refilled field refuses it | `the_live_view_never_shows_the_filled_password` |
| M4 input and frames after the step ended | `ended` flag (lock, check result, deadline); input only on the held page | `a_lock_closes_frames_and_input_at_once`, `input_stops_when_the_page_leaves_the_held_login_page` |
| M5 unhardened dashboard, unzeroed copies | `harden()` with the proxy socket; fixed-capacity body and request-line buffers. **Not changed:** hyper's buffers, serde_json's scratch buffer, the browser's copies | `the_request_line_never_reallocates` |
| M6 silent guesses while unlocked | `already_unlocked` | `dashboard_failures_never_block_the_terminal_and_no_unlock_while_unlocked` |
| L1 MAX_STEPS race | count and insert under one lock | — |
| L2 "done" without moving on | the held URL must change too; a logo or "cancel" click is **not** covered | covered indirectly (`input_stops_when_the_page_leaves_the_held_login_page`: a field-less moment on the held page does not end it) |
| L3 browser saves the master password | text field drawn as dots | — (browser) |
| L4 plist template | the workspace dashboard's template stays; the logins dashboard is a separate LaunchDaemon with its own template (`tools/broker/logins-dashboard.plist.example`, deployed by `tools/broker/deploy-logins-dashboard.sh`) | `tools/tests/test-deploy-logins-dashboard.sh` |
| L5 coordinates before the first frame | bounded by the live viewport | — |
| Tests that did not test their claim | the session-peer test replaced by tests of the production proxy check and the real socket wiring; the dashboard positive caller is now a separate uid; lock and navigation checked for immediate refusal | as above |
