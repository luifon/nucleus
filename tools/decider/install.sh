#!/usr/bin/env bash
# Install the decider on the public machine (ADR-049 package S1).
#
#   tools/decider/install.sh --binary <nucleus-decider> --config <decider.toml> [--apply]
#
# Without --apply (the default) it prints every step it would take and
# changes nothing. With --apply it needs root and runs them. It never touches
# the reverse proxy: it prints the route to add there.
set -euo pipefail

apply=0
binary=""
config=""
while [ $# -gt 0 ]; do
  case "$1" in
    --apply) apply=1 ;;
    --binary) binary="${2:?--binary needs a path}"; shift ;;
    --config) config="${2:?--config needs a path}"; shift ;;
    *) echo "usage: $0 --binary <nucleus-decider> --config <decider.toml> [--apply]" >&2; exit 2 ;;
  esac
  shift
done
[ -n "$binary" ] && [ -n "$config" ] || { echo "usage: $0 --binary <nucleus-decider> --config <decider.toml> [--apply]" >&2; exit 2; }
[ -f "$binary" ] || { echo "no binary at $binary" >&2; exit 1; }
[ -f "$config" ] || { echo "no settings file at $config" >&2; exit 1; }

here="$(cd "$(dirname "$0")" && pwd)"
user=nucleus-decider
etc=/etc/nucleus-decider
var=/var/lib/nucleus-decider
bin=/usr/local/bin/nucleus-decider
unit=/etc/systemd/system/nucleus-decider.service

if [ "$apply" = 1 ] && [ "$(id -u)" != 0 ]; then
  echo "--apply needs root" >&2
  exit 1
fi

step() {
  if [ "$apply" = 1 ]; then
    echo "+ $*"
    "$@"
  else
    echo "would run: $*"
  fi
}

if [ "$apply" = 1 ] && id "$user" >/dev/null 2>&1; then
  echo "user $user exists"
else
  step useradd --system --no-create-home --home-dir "$var" --shell /usr/sbin/nologin "$user"
fi
step install -o root -g root -m 0755 "$binary" "$bin"
step install -d -o root -g "$user" -m 0750 "$etc"
step install -o root -g "$user" -m 0640 "$config" "$etc/decider.toml"
step install -d -o "$user" -g "$user" -m 0700 "$var"
if [ "$apply" = 1 ] && [ -e "$var/decider.key" ]; then
  echo "key exists: $var/decider.key"
else
  step runuser -u "$user" -- "$bin" keygen --config "$etc/decider.toml"
fi
if [ "$apply" = 1 ] && [ -e "$var/state.json" ]; then
  echo "state file exists: $var/state.json (never replaced)"
else
  step runuser -u "$user" -- "$bin" init --config "$etc/decider.toml"
fi
step install -o root -g root -m 0644 "$here/nucleus-decider.service.example" "$unit"
step systemctl daemon-reload
step systemctl enable --now nucleus-decider
echo "the decider's public key (for [swarm] decider_key on every node): run '$bin pubkey --config $etc/decider.toml' as $user"
echo "reverse proxy: route the decider's hostname (NUCLEUS_DECIDER_URL on the nodes) to http://127.0.0.1:7390 with HTTPS; this script does not change the proxy"
