#!/usr/bin/env python3
"""PostToolUse hook for the `Skill` tool: record one use of the skill in the
record of skill use (ADR-049 §4.4) through `nucleus skills record-use`.

The file keeps its old name because `.claude/settings.json` (a settings file
the approvals hook protects) calls it by that name. It no longer writes the
`last_used` frontmatter stamp (ruling D8.1): the dashboard's skills page and
the skill-gap learner's idle archive read the last use from the record, in
`memory/skill_learner.db`, written only by `nucleus_core::skill_learner`.

What it does: reads the hook JSON on stdin; for a `Skill` call, runs
`<workspace>/target/release/nucleus skills record-use` with the same JSON on
stdin, from the workspace. The binary decides everything else: whether the
name is a skill of the committed or the private tree, which profile, task and
session used it (from the process tree), and the one row it writes.

The workspace: `$CLAUDE_PROJECT_DIR` (else the payload's `cwd`). In a linked
worktree of a live checkout it is the main checkout, resolved through git's
common dir, because the worktree has no `.nucleus/` and no `memory/` of its
own; in a test instance (`nucleus.toml` `[instance] test`, ADR-049
package 2, fail closed) it is the worktree itself.

Bounds: it never blocks or fails the session. git gets at most GIT_LIMIT
seconds, the recorder at most RECORD_LIMIT seconds (it is killed after that;
it stops itself after 3 seconds), so the hook returns within about
GIT_LIMIT + RECORD_LIMIT seconds plus Python's start. It prints nothing and
exits 0 on every failure: a missing binary, a crash, a timeout, bad input.
"""
import json
import os
import subprocess
import sys

GIT_LIMIT = 2
RECORD_LIMIT = 5
MAX_PAYLOAD = 1024 * 1024


def main() -> int:
    try:
        raw = sys.stdin.buffer.read(MAX_PAYLOAD)
        data = json.loads(raw.decode("utf-8", "replace"))
    except Exception:
        return 0
    if not isinstance(data, dict) or data.get("tool_name") != "Skill":
        return 0
    repo = os.environ.get("CLAUDE_PROJECT_DIR") or data.get("cwd") or ""
    if not isinstance(repo, str) or not repo:
        return 0
    workspace = main_checkout(repo)
    if workspace != repo and (marked_test(repo) or marked_test(workspace)):
        workspace = repo
    binary = os.path.join(workspace, "target", "release", "nucleus")
    if not os.access(binary, os.X_OK):
        return 0
    try:
        subprocess.run(
            [binary, "skills", "record-use"],
            input=raw,
            cwd=workspace,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=RECORD_LIMIT,
            check=False,
        )
    except Exception:
        pass
    return 0


def marked_test(root: str) -> bool:
    """True unless <root>/nucleus.toml is missing, or is TOML whose
    instance.test is false or absent (core/src/instance.rs marked_test, fail
    closed). Without a TOML reader (Python before 3.11), any mention of
    `instance` counts as a test instance."""
    path = os.path.join(root, "nucleus.toml")
    try:
        with open(path, "rb") as f:
            raw = f.read()
    except FileNotFoundError:
        return False
    except OSError:
        return True
    try:
        import tomllib  # Python 3.11+
    except ImportError:
        return b"instance" in raw
    try:
        doc = tomllib.loads(raw.decode("utf-8"))
    except Exception:
        return True
    inst = doc.get("instance")
    if inst is None:
        return False
    if not isinstance(inst, dict):
        return True
    return inst.get("test", False) is not False


def main_checkout(repo: str) -> str:
    """Return the main checkout of the repository that contains `repo`.

    In a linked worktree `--git-common-dir` points at the main checkout's
    `.git`; stripping that component gives the directory that holds
    `.nucleus/`. Falls back to `repo` when git is unavailable or the path is
    not a git work tree.
    """
    try:
        out = subprocess.run(
            ["git", "-C", repo, "rev-parse", "--path-format=absolute", "--git-common-dir"],
            capture_output=True,
            text=True,
            timeout=GIT_LIMIT,
        )
    except Exception:
        return repo
    common = out.stdout.strip()
    if out.returncode != 0 or not common:
        return repo
    common = common.rstrip("/")
    if os.path.basename(common) == ".git":
        root = os.path.dirname(common)
        if os.path.isdir(root):
            return root
    return repo


if __name__ == "__main__":
    try:
        main()
    except Exception:
        pass
    sys.exit(0)
