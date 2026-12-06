# The decider (ADR-049 §2.2, package S1)

A small service on the public machine that names the primary of the swarm
from the nodes' signed reports. Its crate is `decider/` (binary
`nucleus-decider`); it does not contain nucleus-core. The rule, the state file
and the request checks are described in `decider/src/rule.rs`,
`decider/src/state.rs` and `decider/src/server.rs`, and in the implementation
notes ("Package S1: the decider").

## Files

- `decider.toml.example`: the settings (instance kind, listen address, the
  ordered list with each node's public key, the timing values, the request
  limits). The real file is `/etc/nucleus-decider/decider.toml`
  (`/etc/<prefix>-decider/` for a custom deployment prefix);
  `tools/deploy/setup-decider.sh --print-config-template` prints it with this
  instance's paths.

The installation on the public server (the decider's own user and hardened
unit, its own TLS front on the operator's port, the receiver of its
certificate) and the certificate job on the machine with the DNS token are
`tools/deploy/setup-decider.sh` and `tools/deploy/setup-decider-cert.sh`;
`tools/deploy/README.md`, "The decider", gives the order of the steps.

## What it holds

Its settings (node names, public keys, timing values), its own signing key
(`/var/lib/nucleus-decider/decider.key`, mode 0600) and its state file
(`/var/lib/nucleus-decider/state.json`: the term, the primary, the list in
effect, the time of the last answer to the primary, each node's last report
number, the history of changes). Reports are kept in memory only. Logs (the
journal): one line per change of what it names, one line per refused
request with its reason word; no addresses and no request bodies.

## The TLS front

The decider has its own TLS front (a second Caddy process, never the
server's own web server). It has no access log: it would record the nodes'
public addresses and report times, which the decider itself does not keep.
It forwards only the decider's routes, with the decider's body limit. Caddy
has no request rate limit of its own: the decider limits each node after
the signature check; a flood of unsigned requests is the firewall's to
limit (allow the front's port only from where the nodes connect, when that
is known).

## Commands

    nucleus-decider check  --config <file>   # validate, print the list version
    nucleus-decider keygen --config <file>   # create key_file, print the public key
    nucleus-decider pubkey --config <file>
    nucleus-decider init   --config <file> [--term-floor <n>]
    nucleus-decider serve  --config <file>

`init` writes a new state file and never replaces one. It is for a lost or
damaged state file: the new file does not say which validity the last answer
had, so the first naming after it waits for the bound (`validity` at most
300 s, plus the grace) from the decider's start; every start waits at least
the stored and configured validity plus the grace before it names another
node. A decider whose state
file is missing, damaged or from a newer version names nobody until the
operator restores the file or runs `init`; after a lost state file give
`--term-floor` a value above every term the nodes have seen (`nucleus swarm
status` on each node shows its highest term), because a node refuses an
answer with a lower term than it has seen.

## A test decider

For a test swarm: `instance = "test"`, its own key and port, started by
hand (`nucleus-decider serve --config <test file>`), in-process by the
tests, or installed beside the live one with a test prefix
(`NUCLEUS_LAUNCHD_PREFIX`, `tools/deploy/setup-decider.sh`).
