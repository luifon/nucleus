---
description: Sensitive values stay in .env — committed source must never contain personal identifiers. Three enforcement layers backstop the rule.
---

# Secrets stay in `.env`

Any value that identifies a specific operator, account, contact, or
location goes in `.env` (gitignored) and is referenced via env var. The
incident on 2026-05-16 — phone number, LID, trash-account email leaked
into committed files — is the reason this rule has teeth, not just text.

## What counts as sensitive

- Phone numbers, LIDs, WhatsApp JIDs
- Email addresses (yours and any third party's)
- API tokens, OAuth credentials, keys
- Absolute paths under `/Users/<your-user>/` or `/home/<your-user>/`
- Public hostnames you control
- Anyone's name (use `${USER_NAME}` substitution)
- **Personal information of any kind** — anything identifying a person,
  account, contact, or external party
- **Operator-personal-skill content** — anything belonging to a skill in
  the gitignored `.nucleus/.claude/skills/` (not the repo-wired
  `.claude/skills/`; see ADR-032)
- Anything that would be regrettable in public `git blame` (this repo is
  public)

The specific real literals that aren't `.env` values (so the value-scan
can't infer them) go in the machine-wide commit-guard denylist
`~/.config/commit-guard/denylist` (outside every repo, mode 600) — one per
line, matched whole-word, case- and accent-insensitively. Never put a real
value in the committed `.claude/secret-strings.example`, which only shows
the format.

## How to route it

| You're writing | Right move |
|---|---|
| Code that needs an identifier | Read from env (e.g., `settings.whatsapp.allowed_chat_ids`) |
| Persona / prompt template | Use the `${USER_NAME}` placeholder, substituted at load via `nucleus_core::config::substitute()` |
| `.env.example` | Obviously-fake placeholders (`5511999999999`, `you@example.com`), never real values |
| ADR / docs | Refer by role ("the trash account", `$NUCLEUS_PERSONAL_EMAIL`), never the literal — including any external party (name them by role, not literally) |
| Test data | Synthetic values, not redacted real values |
| A tool/skill that integrates a specific external product | It's operator-personal → `.nucleus/.claude/skills/` + `.env`, never committed under `tools/`/`core/`/`chores/` |
| A sensitive literal that isn't an `.env` value | Add it to `~/.config/commit-guard/denylist` so both guards catch it, in every repo on the machine |

## Enforcement layers

**Machine-wide commit guard.** `git config --global core.hooksPath` points
at `~/.config/git/hooks/`; every hook there is a symlink to
`~/.config/commit-guard/hook`. Its `pre-commit` runs
`~/.config/commit-guard/scan staged` (every added line and the path of every
added, copied or renamed file) and its `commit-msg` runs `scan message` (the
commit message), both against the denylist. Then it runs the repository's
own hook of the same name from `.git/hooks/`, so Nucleus's `pre-commit` and
`pre-push` still run after it. A term that belongs in one repository is
exempted there with `git config --local --add commit-guard.allow '<term>'`.

**Nucleus layers.** The three call sites below run `tools/check-secrets.sh`,
which scans for **four** things: `.env` values (substring), the commit-guard
denylist (through the same scanner), generic PII heuristics (emails / JIDs /
phones / home paths), and operator-personal-skill names
(`.nucleus/.claude/skills/` plus `~/.claude/skills/`, minus the repo-wired
`.claude/skills/`; a machine-wide skill whose name is an ordinary word that
tracked files use is exempted by a line in `~/.config/commit-guard/skill-allow`,
outside every repo). For a diff it scans the added lines and the new path of
every file. It also rejects any staged path under `.nucleus/`; a pre-push
hook repeats that path check. Add an env var or a denylist line → all call
sites cover it without code changes.

| Layer | Where | Fires on |
|---|---|---|
| Claude `PreToolUse` on `Write` / `Edit` | `.claude/settings.local.json` (gitignored) | The earliest point — before a leaked value even hits disk |
| Claude `PreToolUse` on `Bash` (matching `git commit`) | same | Before I invoke `git commit` |
| Global git `pre-commit` / `commit-msg` | `~/.config/git/hooks/` → `~/.config/commit-guard/` | Every commit in every repo on the machine (denylist only) |
| Git `pre-commit` hook | `.git/hooks/pre-commit` (not tracked by git ever), run by the global hook | Any `git commit` in this repo, from any source |

Bypass when intentional (e.g., committing a fixture with an env-shaped
value that genuinely belongs in the test): `git commit --no-verify` for
the shell-level hook, or explicitly tell me what to commit and accept
the block.

## Pre-commit audit (manual)

```bash
git diff --cached --no-color | tools/check-secrets.sh
```

Zero output + exit 0 = clean. Same logic the hooks run.
