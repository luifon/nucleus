# Load the operator-private skill tree for interactive Claude Code sessions.
#
# Install: source this file from ~/.zshenv, so interactive, login and
# `zsh -c` shells (tmux windows and Orca terminals, which run `zsh -l`, all
# included) define the function:
#   source <path to this checkout>/tools/claude-wrapper.zsh
#
# Private skills. Operator-private skills live in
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
claude() {
  emulate -L zsh
  local -a args pre
  args=("$@")
  pre=()

  # ── private skills ───────────────────────────────────────────────────────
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

  command claude "${pre[@]}" "${args[@]}"
}
