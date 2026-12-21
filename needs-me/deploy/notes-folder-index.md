---
created: 2026-12-07
source: needs-me
tags: [needs-me]
---
# Needs-me notes

This folder receives tasks for the needs-me list (the Home "What needs me" list) while the homelab is not reachable, and tasks you write by hand.

- `nucleus needs-me add`, the dashboard and the Dock write one note here when they cannot reach the homelab, and say so.
- You can write a note here at any time, online or not: one task, or a list of tasks, in your own words. Name a category, a do-on date or a deadline if you want; a category that does not exist is filed under the closest existing one, and the task's description says so.
- On the homelab, a job checks this folder every 30 minutes (and soon after a note arrives). It takes each note that has not changed for 2 minutes out of this folder first, then adds its tasks to the list and writes the note, with the task ids at the end, into `filed/<YYYY-MM>/`.
- Do not use a word such as `password`, `senha`, `secret` or `credential` in the file name of a note you write on another machine: Syncthing does not copy such a file, so the job never sees it. The text may say "reset the password"; never write the password itself here.
- A note it cannot read as tasks is written into `filed/<YYYY-MM>/` with the reason at the end, and the assistant tells you about it.
- A note you change or write again here after the job took it is a new note: its tasks are added again. Delete a task that is on the list twice.
- Syncthing conflict copies (`*.sync-conflict-*`) are not filed; merge them into the note they copy, or rename them.
- Anyone who can write into this folder can add tasks to the list. The worst case is an unwanted task; delete it.

Do not keep other files here: every markdown file in this folder except this one is read as tasks.
