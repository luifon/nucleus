# claude-wrapper.zsh — the zsh `claude` function: the operator's interactive
# sandbox settings (ADR-041 layer 2) and the operator-private skill tree
# (ADR-032) for sessions started from a shell.
#
# Install: source this file from ~/.zshenv, so interactive, login and
# `zsh -c` shells (tmux windows and Orca terminals, which run `zsh -l`, all
# included) define the function:
#   source <path to this checkout>/tools/claude-wrapper.zsh
#
# 1. Sandbox. When ~/.config/nucleus/sandbox/interactive.json exists (written
#    by tools/sandbox/install-sandbox-settings.sh), every start gets its
#    object as `--settings=<JSON>`, in every folder. The user settings file
#    holds no write list (Claude Code merges lists across scopes, so one
#    there would reach the bots too); the lists reach only the sessions this
#    function starts.
#    - The caller passes its own `--settings` (as `--settings VALUE` or
#      `--settings=VALUE`; VALUE is JSON or a file) that has a `sandbox` key:
#      it chose its own sandbox (a Nucleus launcher with its profile, or the
#      operator on purpose). The arguments are passed unchanged, and no
#      `--add-dir` is added either.
#    - The caller's `--settings` has no `sandbox` key: one object is passed,
#      the caller's keys with the interactive `sandbox` object added.
#    - The file is not valid, more than one `--settings` is given, the
#      caller's settings cannot be read, or jq is missing: the session is
#      not started (a session never starts unsandboxed by mistake). Run
#      `command claude …` to start one without the function.
#    Without the file nothing is added.
#
# 2. Private skills. Operator-private skills live in
#    <main checkout>/.nucleus/.claude/skills/ (gitignored, ADR-032). Claude
#    Code loads a `.claude/skills/` tree only from the project folder or an
#    `--add-dir` folder. When $PWD is inside a Nucleus checkout (the main
#    checkout or a linked worktree, resolved to the main checkout through the
#    common git dir) and that tree exists, `--add-dir=<main>/.nucleus` is
#    added, unless the arguments already name that folder with `--add-dir`.
#    The `=` form is required: `--add-dir` takes every following non-flag
#    argument, so `--add-dir X mcp list` would read `mcp` and `list` as
#    folders; `--add-dir=X` takes exactly one value.
#
# Not covered (ADR-041 implementation notes, "Launchers"; `nucleus sandbox
# doctor` lists them): shells other than zsh, `command claude` or an absolute
# path, `claude-cli://` deep links, the desktop app and IDE extensions. The
# Nucleus bots start `claude` through `env` with their profile's
# `--settings` and do not use this function.

claude() {
  emulate -L zsh
  local -a args pre
  args=("$@")
  pre=()

  # ── the caller's --settings ──────────────────────────────────────────────
  local i n_settings=0 at=0 form="" value=""
  for (( i = 1; i <= ${#args}; i++ )); do
    case "${args[i]}" in
      --) break ;;
      --settings) n_settings=$((n_settings + 1)); at=$i; form=sep; value="${args[i+1]-}"; (( i++ )) ;;
      --settings=*) n_settings=$((n_settings + 1)); at=$i; form=eq; value="${args[i]#--settings=}" ;;
    esac
  done

  local file="$HOME/.config/nucleus/sandbox/interactive.json"
  if [[ -n "${CLAUDE_CONFIG_DIR:-}" ]]; then
    file="$CLAUDE_CONFIG_DIR/sandbox-interactive.json"
  fi
  local caller_sandbox=0 interactive="" caller_obj=""
  if (( n_settings > 0 )); then
    if [[ "$value" =~ '^[[:space:]]*\{' ]]; then
      caller_obj="$(print -r -- "$value" | jq -c . 2>/dev/null)" || caller_obj=""
    elif [[ -f "$value" ]]; then
      caller_obj="$(jq -c . "$value" 2>/dev/null)" || caller_obj=""
    fi
    if [[ -n "$caller_obj" ]] && print -r -- "$caller_obj" | jq -e 'type == "object" and has("sandbox")' >/dev/null 2>&1; then
      caller_sandbox=1
    fi
  fi

  if (( ! caller_sandbox )) && [[ -e "$file" ]]; then
    if ! command -v jq >/dev/null 2>&1; then
      print -u2 "claude: $file exists but jq is missing; not started (command claude … starts without the sandbox)"
      return 1
    fi
    interactive="$(jq -c '
      if (keys == ["sandbox"])
        and .sandbox.enabled == true and .sandbox.failIfUnavailable == true
        and (.sandbox.filesystem.allowWrite | type == "array")
        and (.sandbox.filesystem.denyWrite | type == "array" and length > 0)
      then . else error("incomplete") end' "$file" 2>/dev/null)" || interactive=""
    if [[ -z "$interactive" ]]; then
      print -u2 "claude: $file is not a complete sandbox object; not started. Run tools/sandbox/install-sandbox-settings.sh again"
      return 1
    fi
    if (( n_settings > 1 )); then
      print -u2 "claude: more than one --settings; not started (pass one object)"
      return 1
    fi
    if (( n_settings == 1 )); then
      if [[ -z "$caller_obj" ]] || ! print -r -- "$caller_obj" | jq -e 'type == "object"' >/dev/null 2>&1; then
        print -u2 "claude: the --settings value is not a JSON object or a readable JSON file; not started"
        return 1
      fi
      local composed
      composed="$(jq -cn --argjson c "$caller_obj" --argjson s "$interactive" '$c + $s')" || return 1
      if [[ "$form" == sep ]]; then
        args[at,at+1]=("--settings=$composed")
      else
        args[at]="--settings=$composed"
      fi
    else
      pre+=("--settings=$interactive")
    fi
  fi

  # ── private skills ───────────────────────────────────────────────────────
  if (( ! caller_sandbox )); then
    local top common main nucleus_dir
    top="$(git rev-parse --show-toplevel 2>/dev/null)" || top=""
    if [[ -n "$top" ]]; then
      common="$(git -C "$top" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" || common=""
      main="${common%/.git}"
      [[ -n "$main" && -d "$main" ]] || main="$top"
      nucleus_dir="$main/.nucleus"
      if [[ -f "$main/core/src/claude_session.rs" && -d "$nucleus_dir/.claude/skills" ]]; then
        # `--add-dir` takes one or more values (`--add-dir a b`), or `=a`.
        local arg in_add=0 named=0
        for arg in "${args[@]}"; do
          case "$arg" in
            --add-dir) in_add=1; continue ;;
            --add-dir=*) arg="${arg#--add-dir=}"; in_add=0 ;;
            -*) in_add=0; continue ;;
            *) (( in_add )) || continue ;;
          esac
          if [[ "${arg:A}" == "${nucleus_dir:A}" ]]; then
            named=1
            break
          fi
        done
        (( named )) || pre+=("--add-dir=$nucleus_dir")
      fi
    fi
  fi

  command claude "${pre[@]}" "${args[@]}"
}
