# ADR-056 — External receiver for the operator's DM

Date: 2026-12-25
Status: accepted, implemented. Live check pending.

Changes [[ADR-018]] (files in the operator's DM while the chat session is
off) and [[ADR-033]] (what happens to a DM message then).

## Context

While the marker file `memory/whatsapp-dm-chat.off` exists, the operator's DM
messages start no chat session turn. A program outside Nucleus answers him;
this document calls it the external receiver. The Nucleus bot is the only
program linked to the WhatsApp number, so the receiver gets a message only
when Nucleus hands it over.

Before this change, text and transcribed voice memos were stored in
`work_inbound` and passed to nothing. Documents and images were neither
stored nor recorded, because another program linked to the same number
handled them. That program is no longer used.

## Decision

Everything here applies only to the operator's DM, and only while the marker
file exists. Without the file, text, voice and files take the paths of
ADR-018 and ADR-033. Groups are not affected. A file from another allowed DM
contact is still left alone while the marker exists.

### Files

A document or image is stored in the document library by the same code as
with the chat session on (`archiveMedia` in `inbound_media_flow.ts`): the
same size limit, name rules from the caption, deduplication and silent
enrichment job. `priv:` in the caption still prevents the enrichment. The bot
sends no answer and starts no act job and no vault import, whatever the
caption says; the receiver gets the caption unchanged.

The message is stored in `work_inbound` with `input_kind` `document` or
`image`, the caption as `text`, and the library's document id in `doc_id`.
The id is the stable reference: the library folder can be moved
(`WHATSAPP_DOCUMENTS_DIR`). A file that could not be stored (too large,
download failed, library error) is recorded with the reason in `file_error`.
The bot sends no note about it: the reason is in its log and in the JSON.

### The command

`WHATSAPP_EXTERNAL_RECEIVER_COMMAND` in `.env` names the command: an absolute
path, then arguments. It is in `.env` because it identifies the operator's
setup. Spaces separate arguments; quotes keep spaces in one. The `.env`
reader removes one pair of quotes around the whole value, so a path with
spaces needs a second pair: `"'/path/with a space/receiver' --name x"`. No shell reads
it, so variables, `~` and globs are not expanded. The path is absolute
because launchd does not give the bot the shell's PATH.

The command runs once per message, with one JSON object and a line break on
standard input:

```json
{
  "version": 1,
  "id": 42,
  "message_id": "3EB0…",
  "received_at": "2026-01-02T03:04:05.000Z",
  "kind": "document",
  "forwarded": false,
  "text": "the caption",
  "file": {
    "document_id": "0b9c…",
    "path": "/path/to/nucleus/memory/documents/0b9c….pdf",
    "name": "receipt.pdf",
    "library_name": "receipt",
    "type": "application/pdf",
    "bytes": 48213,
    "error": null
  },
  "quoted": { "message_id": "3EB1…", "author": "bot", "text": "the quoted message" }
}
```

- `id` is `work_inbound.id`.
- `kind` is `text`, `voice`, `document` or `image`. `text` is the message,
  the transcript, or the caption (`""` for a file without one).
- `forwarded` is true for a message the operator forwarded: he did not write
  its text.
- `file` is `null` for text and voice. `path` is read from the library at
  each run. It is `null` when the file was not stored (`error` says why) or
  is no longer in the library. The receiver reads the file and must not
  change or delete it.
- `quoted` is `null` when the message is not a reply. `author` is `operator`,
  `bot` or `unknown`; `text` is `null` when the bot does not have the
  content.

The working directory is the workspace root. The environment has only `HOME`,
`USER`, `LOGNAME`, `SHELL`, `PATH`, `TMPDIR`, the locale variables and `TZ`;
the values of `.env`, which the bot's own environment holds, are not passed.
A run has `[whatsapp.external_receiver] timeout_secs` (`nucleus.toml`,
default 60) to end. After that its process group gets SIGTERM, and SIGKILL
two seconds later, and the run counts as failed. The command's output is
logged after the secret filter, with the rules for a shared audience, and at
most 2000 characters per stream.

The receiver answers with `nucleus whatsapp-send`. The outbound path, the
target policy and the caller checks are unchanged.

### Delivery

The table `external_delivery` of `memory/whatsapp.db` holds one row per
message: `inbound_id`, `status` (`pending`, `delivered`), `attempts`,
`next_attempt_at` (milliseconds), `last_error`, `delivered_at`. The row is
written in the same transaction as the message, so a message is not recorded
without being queued. The bot is the only writer (ADR-020).

- Only exit code 0 within the time limit marks a message delivered.
- After a failure the message waits 5 s, then twice as long after each
  further failure, at most 5 minutes. There is no last attempt.
- Messages go one at a time, in the order they reached the bot. A failed
  message holds back the ones after it. A message also waits while a direct
  message that arrived before it is still being handled, for example a voice
  memo being transcribed; this wait ends after 10 minutes.
- A message marked delivered is never sent again. When the row cannot be
  written after exit code 0, the write is repeated and the command is not.
- When the bot stops, it waits 3 seconds for the current run and then ends
  it. If the bot dies during a run, it cannot know the result, and the
  message is sent again after the restart. A receiver that must not process
  a message twice compares `id` with the ones it has accepted.

Messages recorded while no command is set are not queued, and are not sent
when one is set later. Queued messages are delivered also after the marker
file is removed, because the chat session never got them. When the setting is
removed they stay queued. When the setting cannot be used (no absolute path,
an open quote), the bot logs an error at its start and keeps queueing.

## Alternatives

- **The receiver reads `work_inbound` itself.** Rejected: it would have to
  poll another program's database and keep its own delivery state.
- **An HTTP request.** Rejected: it needs an address, a credential and a
  listening receiver. A command can make that request when it is needed.
- **Skip a message after some failures.** Rejected: the operator would not
  learn that a message was lost, and the order would change.

## Limits

- A message the receiver always refuses blocks the ones after it until the
  receiver accepts it. The log has a warning for each attempt.
- Other message types (a video without a caption, a sticker, a location) are
  not recorded, as with the chat session on. A message inside a wrapper
  (disappearing messages) is unwrapped when it is a file or when a command is
  set; otherwise it is not recorded. A video with a caption is
  recorded as text.
- A voice memo whose transcription fails is not recorded; the bot sends the
  operator the existing note.
