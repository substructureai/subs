---
title: Conversations
group: Building agents
---

A session keeps the whole conversation. You do not build a chat backend: send
messages, read the stream, and read the history when you need it.

## Sending

Each message is a request to `main`, with an id you choose:

```json
{"type": "send", "id": "turn-7", "kind": "branch", "branch": "main", "body": {"content": "And in Paris?"}}
```

- A repeat of an id does nothing, so a client can retry a send safely.
- A message sent while `main` is busy waits its turn.
- The first message names the owner, `"owner": "u1"`, and a config. Later ones
  need neither.

## Stopping a turn

Close it as cancelled. Everything it was running stops: the model call, tool
calls and subagents.

```json
{"type": "close", "call": "turn-7", "outcome": "cancelled"}
```

## Reading the history

The messages on `main`, oldest first:

```sh
curl 'localhost:4000/sessions/s1/nodes?branch=main'
```

Each node's body is a message, `{role, content}`, or a config, `{config}`.
Roles are `user`, `assistant`, `tool` and `system`. Content is a list of parts:
`text`, `tool_call`, `reasoning` and `blob`.

## Editing and retrying

History is never changed. Instead, point a branch elsewhere.

To edit a message, fork a branch at the node before it, and send the new text
there:

```json
{"type": "fork", "branch": "edit-1", "tip": "n4", "worker": "default"}
```

```json
{"type": "send", "id": "turn-8", "kind": "branch", "branch": "edit-1", "body": {"content": "And in Lyon?"}}
```

Or move `main` itself back, and send again:

```json
{"type": "reset", "branch": "main", "tip": "n4"}
```

A reset cancels any call made from a node it leaves behind. The old nodes stay
in the history, and another branch can still point at them.

## Many conversations in one session

A session can hold any number of branches. Each works on its own requests, with
its own config, and they share the history up to where they forked. Subagents
and compaction use branches the same way.
