# Machine-wide names of an instance (ADR-049 §6 step 2), for the install
# scripts. Source it; do not run it.
#
# instance_names <workspace root> sets:
#   INSTANCE_PREFIX  NUCLEUS_LAUNCHD_PREFIX (environment, else <root>/.env),
#                    default dev.nucleus (the live instance)
#   INSTANCE_DEFAULT 1 for the default prefix, else empty
#   NAME_BASE        `nucleus` for the default prefix, else the prefix
#   UNIT_PREFIX      `nucleus` for the default prefix, else the prefix with
#                    `.` as `-` (core/src/instance.rs systemd_unit_prefix)
#
# With the default prefix every name is today's (nucleus-node,
# nucleus-signer, dev.nucleus.signer, …): rename_node_paths and
# rename_signer_names then change nothing.

instance_names() {
  local root="$1" p="${NUCLEUS_LAUNCHD_PREFIX:-}"
  if [ -z "$p" ] && [ -f "$root/.env" ]; then
    p="$(sed -n 's/^\(export \)\{0,1\}NUCLEUS_LAUNCHD_PREFIX=//p' "$root/.env" | tail -1 | tr -d "\"'" | tr -d '[:space:]')"
  fi
  INSTANCE_PREFIX="${p:-dev.nucleus}"
  if [ "$INSTANCE_PREFIX" = dev.nucleus ]; then
    INSTANCE_DEFAULT=1; NAME_BASE=nucleus; UNIT_PREFIX=nucleus
  else
    INSTANCE_DEFAULT=""; NAME_BASE="$INSTANCE_PREFIX"; UNIT_PREFIX="${INSTANCE_PREFIX//./-}"
  fi
}

# stdin → stdout: the node daemon's install paths under the instance's names
# (/usr/local/lib/<base>-node, /etc/<base>-node).
rename_node_paths() {
  if [ -n "$INSTANCE_DEFAULT" ]; then cat; return; fi
  sed -e "s|/usr/local/lib/nucleus-node|/usr/local/lib/$NAME_BASE-node|g" -e "s|/etc/nucleus-node|/etc/$NAME_BASE-node|g"
}

# stdin → stdout: the signer's names under the instance's names
# (nucleus-signer → <base>-signer, dev.nucleus.signer → <prefix>.signer).
rename_signer_names() {
  if [ -n "$INSTANCE_DEFAULT" ]; then cat; return; fi
  sed -e "s|dev\.nucleus\.signer|$INSTANCE_PREFIX.signer|g" -e "s|nucleus-signer|$NAME_BASE-signer|g"
}
