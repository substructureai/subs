---
title: Durability
group: Running it
---

Every session is a log. subs writes each change to it before it acts, and a
change it reports has reached the disk.

## What survives a restart

Everything in the log: every message, call, close and branch. When subs starts,
it reads which calls were open, and runs each again:

- A model call is made again, from the same path, and gives the same request
  bytes, so the prompt cache holds.
- A tool call is sent again with the same call id and a higher `attempt`. An
  executor uses the id to avoid doing a side effect twice.
- A decision is asked again.
- A call no executor runs, such as an interrupt or a client tool, keeps
  waiting.

## What does not

- Progress: the model's text as it streams. A client sees the answer when the
  call closes.
- Work a call had done but not reported.

## Ids make retries safe

Whoever makes a message or a call picks its id. A second action with an id that
exists does nothing, and so does a fork of a branch already at that tip. So a
client can resend a message it is unsure of, and a worker's decision applied
twice changes nothing more.

## Storage

One SQLite file holds every session, with write-ahead logging and full sync. A
command is one transaction: all of it is written, or none. Sessions' [files](./90-files.md)
are in a second file, saved just before the call that made them closes.

Decisions are logged. Replaying the log never asks a worker again, so a worker
need not give the same answer twice.
