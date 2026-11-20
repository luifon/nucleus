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
  limits). The real file is `/etc/nucleus-decider/decider.toml`.
- `nucleus-decider.service.example`: the systemd system unit, run as the
  `nucleus-decider` user, writable only `/var/lib/nucleus-decider`.
- `install.sh`: prints the install steps (`--apply` runs them as root).

## What it holds

Its settings (node names, public keys, timing values), its own signing key
(`/var/lib/nucleus-decider/decider.key`, mode 0600) and its state file
(`/var/lib/nucleus-decider/state.json`: the term, the primary, the list in
effect, the time of the last answer to the primary, each node's last report
number, the history of changes). Reports are kept in memory only. Logs (the
journal): one line per change of what it names, one line per refused
request with its reason word; no addresses and no request bodies.

## Commands

    nucleus-decider check  --config <file>   # validate, print the list version
    nucleus-decider keygen --config <file>   # create key_file, print the public key
    nucleus-decider pubkey --config <file>
    nucleus-decider init   --config <file> [--term-floor <n>]
    nucleus-decider serve  --config <file>

`init` writes a new state file and never replaces one. A decider whose state
file is missing, damaged or from a newer version names nobody until the
operator restores the file or runs `init`; after a lost state file give
`--term-floor` a value above every term the nodes have seen (`nucleus swarm
status` on each node shows its highest term), because a node refuses an
answer with a lower term than it has seen.

## A test decider

For a test swarm: `instance = "test"`, its own key and port, started by
hand (`nucleus-decider serve --config <test file>`) or in-process by the
tests. Nothing in this folder is installed by any Nucleus command.
