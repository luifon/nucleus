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

It is the project entry of this repository's `.claude/settings.json`: it
records the operator's own sessions. A session Nucleus started
(`NUCLEUS_SESSION` set) records through its own `--settings` hook, which
runs the binary directly (`core/src/session_settings.rs`, ADR-049 C4 fix
round); this script then does nothing. A Nucleus session that did not get
that hook (its sandbox could write the binary) is not recorded.
`--workspace <root>` names the workspace explicitly (tests).

Without `--workspace` the workspace is `$CLAUDE_PROJECT_DIR` (else the payload's `cwd`). In a linked
worktree of a live checkout it is the main checkout, resolved through git's
common dir, because the worktree has no `.nucleus/` and no `memory/` of its
own; in a test instance (`nucleus.toml` `[instance] test`, ADR-049
package 2, fail closed) it is the worktree itself.

Bounds: it never blocks or fails the session. git gets at most GIT_LIMIT
seconds, the recorder at most RECORD_LIMIT seconds (it is killed after that;
its own process ends after 3 seconds from its start), so the hook returns
within about GIT_LIMIT + RECORD_LIMIT seconds plus Python's start. It prints
nothing and exits 0 on every failure: a missing binary, a crash, a timeout,
bad input.

Failures are not silent (C8 review C8-1): when the workspace is known and
the recorder is missing, cannot start, is killed or exits non-zero, one line
`<UTC time>\t<kind>` is appended to FAILURE_LOG under the workspace (kinds:
FAILURE_KINDS; no skill name, no payload text). At FAILURE_LOG_MAX bytes the
file is renamed to `<log>.1` (one copy kept). `nucleus skills uses`, the
dashboard and the learner's archive read it.
"""
import json
import os
import stat
import subprocess
import sys
import time

GIT_LIMIT = 2
RECORD_LIMIT = 5
MAX_PAYLOAD = 1024 * 1024
# The same values as core/src/skill_learner/uses.rs (a Rust test compares).
FAILURE_LOG = "memory/logs/skill-use-failures.log"
FAILURE_LOG_MAX = 64 * 1024
EXIT_KINDS = {10: "settings", 11: "store", 12: "write", 13: "deadline", 14: "payload"}
FAILURE_KINDS = ("missing-binary", "spawn", "timeout", "deadline", "settings", "store", "write", "payload", "failed")


def log_failure(workspace: str, kind: str) -> None:
    """Append one bounded line; never raises. The folders and the file are
    opened relative to their parent's descriptor without following a link
    (C4 review C4-2): a link, a FIFO or any other type writes nothing."""
    if kind not in FAILURE_KINDS:
        kind = "failed"
    dir_flags = os.O_RDONLY | os.O_DIRECTORY | getattr(os, "O_NOFOLLOW", 0)
    fds = []
    try:
        root = os.open(workspace, os.O_RDONLY | os.O_DIRECTORY)
        fds.append(root)
        memory = os.open("memory", dir_flags, dir_fd=root)
        fds.append(memory)
        try:
            os.mkdir("logs", 0o700, dir_fd=memory)
        except FileExistsError:
            pass
        logs = os.open("logs", dir_flags, dir_fd=memory)
        fds.append(logs)
        if os.fstat(logs).st_uid != os.geteuid():
            return
        name = os.path.basename(FAILURE_LOG)
        for n in (name, name + ".1"):
            try:
                st = os.stat(n, dir_fd=logs, follow_symlinks=False)
            except FileNotFoundError:
                continue
            if not stat.S_ISREG(st.st_mode):
                return
        try:
            if os.stat(name, dir_fd=logs, follow_symlinks=False).st_size >= FAILURE_LOG_MAX:
                os.replace(name, name + ".1", src_dir_fd=logs, dst_dir_fd=logs)
        except FileNotFoundError:
            pass
        flags = os.O_WRONLY | os.O_APPEND | os.O_CREAT | getattr(os, "O_NOFOLLOW", 0) | os.O_NONBLOCK
        fd = os.open(name, flags, 0o600, dir_fd=logs)
        fds.append(fd)
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            return
        stamp = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        os.write(fd, f"{stamp}\t{kind}\n".encode())
    except Exception:
        pass
    finally:
        for fd in fds:
            try:
                os.close(fd)
            except Exception:
                pass


def main() -> int:
    try:
        raw = sys.stdin.buffer.read(MAX_PAYLOAD)
        data = json.loads(raw.decode("utf-8", "replace"))
    except Exception:
        return 0
    if not isinstance(data, dict) or data.get("tool_name") != "Skill":
        return 0
    named = workspace_argument(sys.argv[1:])
    if named is not None:
        workspace = named
    else:
        if os.environ.get("NUCLEUS_SESSION"):
            return 0  # the session's --settings entry records this use
        repo = os.environ.get("CLAUDE_PROJECT_DIR") or data.get("cwd") or ""
        if not isinstance(repo, str) or not repo:
            return 0
        workspace = main_checkout(repo)
        if workspace != repo and (marked_test(repo) or marked_test(workspace)):
            workspace = repo
    if not os.path.isabs(workspace):
        return 0
    binary = os.path.join(workspace, "target", "release", "nucleus")
    if not os.access(binary, os.X_OK):
        log_failure(workspace, "missing-binary")
        return 0
    try:
        done = subprocess.run(
            [binary, "skills", "record-use"],
            input=raw,
            cwd=workspace,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=RECORD_LIMIT,
            check=False,
        )
    except subprocess.TimeoutExpired:
        log_failure(workspace, "timeout")
        return 0
    except Exception:
        log_failure(workspace, "spawn")
        return 0
    if done.returncode != 0:
        log_failure(workspace, EXIT_KINDS.get(done.returncode, "failed"))
    return 0


def workspace_argument(argv):
    """The value of `--workspace <root>` or `--workspace=<root>`, else None."""
    for i, a in enumerate(argv):
        if a == "--workspace" and i + 1 < len(argv):
            return argv[i + 1]
        if a.startswith("--workspace="):
            return a.split("=", 1)[1]
    return None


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
