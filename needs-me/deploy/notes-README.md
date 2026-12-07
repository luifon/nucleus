---
created: 2026-12-07
source: needs-me
tags: [needs-me]
---
# Needs-me notes

This folder receives tasks for the needs-me list (the Home "What needs me" list) while the homelab is not reachable, and tasks you write by hand.

- `nucleus needs-me add`, the dashboard and the Dock write one note here when they cannot reach the homelab, and say so.
- You can write a note here at any time, online or not: one task, or a list of tasks, in your own words. Name a category, a do-on date or a deadline if you want; a category that does not exist is filed under the closest existing one, and the task's description says so.
- On the homelab, a job checks this folder every 30 minutes (and soon after a note arrives). It reads each note that has not changed for 2 minutes, adds its tasks to the list, writes their ids at the end of the note and moves it to `filed/<YYYY-MM>/`.
- A note it cannot read as tasks stays here, and the assistant tells you about it.
- Syncthing conflict copies (`*.sync-conflict-*`) are not filed; merge them into the note they copy, or rename them.

Do not keep other files here: every markdown file in this folder except this one is read as tasks.
