#!/usr/bin/env python3
"""PostToolUse hook for the `Skill` tool — stamp `last_used: <today>` on the
invoked skill's SKILL.md frontmatter.

Why this exists: the dashboard's Skills page and the skill-gap-learner read
`last_used` straight from frontmatter, but the ONLY writer of that field was
the skill-gap-learner when it *patches* a skill. A skill that merely *runs*
(a skill firing every weekday, say) never bumped `last_used`, so it showed
as "never fired" forever. This hook closes that gap deterministically: it
fires on every `Skill` invocation, in every Nucleus surface, because all
bot/fire sessions `cd` into the repo and load `.claude/settings.json`.

Contract: reads the Claude Code PostToolUse hook JSON on stdin. No-op (exit 0)
for anything that isn't a `Skill` invocation or a skill we can't locate in the
skill trees below. NEVER blocks or errors out — always exits 0.

Skill trees (ADR-008), every existing match is stamped:
  - user-global:        $HOME/.claude/skills/<name>/SKILL.md, or
                        $CLAUDE_CONFIG_DIR/skills/<name>/SKILL.md when the
                        session has its own configuration folder (a test
                        instance, ADR-049 package 2)
  - operator-private:   <main checkout>/.nucleus/.claude/skills/<name>/SKILL.md
                        (gitignored; loaded via --add-dir .nucleus). The main
                        checkout is resolved through git's common dir, because
                        a linked worktree has no .nucleus/ of its own.
  - repo-committed:     $CLAUDE_PROJECT_DIR/.claude/skills/<name>/SKILL.md

Scope note: this only writes `last_used`. Failure tracking
(`last_failure` / `failure_count_30d`) needs the skill's *work* outcome, which
the Skill PostToolUse payload doesn't carry (it reports only that dispatch
succeeded) — that's a separate mechanism, intentionally not done here.
"""
import datetime
import json
import os
import re
import subprocess
import sys
import tempfile


def main() -> int:
    try:
        data = json.load(sys.stdin)
    except Exception:
        return 0
    if data.get("tool_name") != "Skill":
        return 0

    tool_input = data.get("tool_input") or {}
    tool_response = data.get("tool_response") or {}
    name = tool_input.get("skill") or tool_response.get("commandName")
    if not name or not isinstance(name, str):
        return 0
    # Plugin-namespaced skills (e.g. "skill-creator:skill-creator") live in a
    # plugin tree, not our roots. Strip the namespace and try the bare dir;
    # if it doesn't resolve below it's a harmless no-op.
    bare = name.split(":")[-1].strip()
    if not bare or "/" in bare or bare.startswith("."):
        return 0  # defensive: never let a weird name escape the skill trees

    home = os.environ.get("HOME") or os.path.expanduser("~")
    config_dir = os.environ.get("CLAUDE_CONFIG_DIR") or os.path.join(home, ".claude")
    repo = os.environ.get("CLAUDE_PROJECT_DIR") or data.get("cwd") or ""
    candidates = [os.path.join(config_dir, "skills", bare, "SKILL.md")]
    if repo:
        # ADR-049 package 2 fix round, P2-06: a test instance's worktree
        # never stamps another checkout's private skills; it uses its own
        # .nucleus. A live worktree keeps the main checkout's tree.
        main = main_checkout(repo)
        if main != repo and (marked_test(repo) or marked_test(main)):
            main = repo
        candidates.append(
            os.path.join(main, ".nucleus", ".claude", "skills", bare, "SKILL.md")
        )
        candidates.append(os.path.join(repo, ".claude", "skills", bare, "SKILL.md"))

    today = datetime.date.today().isoformat()  # local date, YYYY-MM-DD
    for path in candidates:
        if os.path.isfile(path):
            stamp(path, today)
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
            timeout=5,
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


def stamp(path: str, today: str) -> None:
    """Set `last_used: <today>` in the SKILL.md frontmatter, atomically.

    Updates the existing line if present, else appends it inside the
    frontmatter block. Skips the write if it's already today (avoids needless
    mtime churn and write races between concurrent sessions). Refuses to touch
    a file with no frontmatter rather than fabricate one.
    """
    try:
        with open(path, "r", encoding="utf-8") as f:
            text = f.read()
    except Exception:
        return

    m = re.match(r"^---\n(.*?\n)---\n?", text, re.DOTALL)
    if not m:
        return  # no frontmatter block — leave it alone
    fm = m.group(1)
    rest = text[m.end():]

    new_line = f"last_used: {today}"
    line_re = re.compile(r"^last_used:.*$", re.MULTILINE)
    if line_re.search(fm):
        if re.search(rf"^last_used:\s*{re.escape(today)}\s*$", fm, re.MULTILINE):
            return  # already stamped today
        fm = line_re.sub(new_line, fm, count=1)
    else:
        if not fm.endswith("\n"):
            fm += "\n"
        fm += new_line + "\n"

    out = f"---\n{fm}---\n{rest}"
    tmp = None
    try:
        fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path), prefix=".skill-stamp-")
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(out)
        os.replace(tmp, path)  # atomic on POSIX
    except Exception:
        if tmp:
            try:
                os.unlink(tmp)
            except Exception:
                pass


if __name__ == "__main__":
    sys.exit(main())
