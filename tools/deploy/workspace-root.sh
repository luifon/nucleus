# shellcheck shell=bash
# Sourced by tools/launchd/install.sh and tools/systemd/install.sh: the
# checkout an install runs from becomes __WORKSPACE_ROOT__ in every unit
# (WorkingDirectory, the binary, the logs). check_workspace_root refuses,
# with a message on stderr, a checkout that cannot be written into a unit
# as it is, and one that the .env says is somewhere else (an .env copied
# from another machine names that machine's checkout).

check_workspace_root() {  # <checkout>
  local root="$1" named
  case "$root" in
    /*) ;;
    *) echo "refused: the workspace root '$root' is not an absolute path" >&2; return 1 ;;
  esac
  # The path goes into sed, plist XML and systemd ExecStart= unquoted.
  if [[ ! "$root" =~ ^[A-Za-z0-9/._+@-]+$ ]]; then
    echo "refused: the checkout path '$root' has a character the unit files cannot carry (allowed: letters, digits, / . _ + @ -); move the checkout" >&2
    return 1
  fi
  if [ -n "${NUCLEUS_WORKSPACE_ROOT:-}" ]; then
    named="$(cd "$NUCLEUS_WORKSPACE_ROOT" 2>/dev/null && pwd -P || true)"
    if [ "$named" != "$(cd "$root" && pwd -P)" ]; then
      echo "refused: .env sets NUCLEUS_WORKSPACE_ROOT=$NUCLEUS_WORKSPACE_ROOT, but this script runs from the checkout $root; set NUCLEUS_WORKSPACE_ROOT to this checkout (an .env copied from another machine keeps that machine's path), or run the script from the checkout it names" >&2
      return 1
    fi
  fi
  return 0
}
