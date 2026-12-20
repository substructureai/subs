---
title: How it works
group: Getting started
---

This page defines the words the rest of the docs use.

## Sessions

A session is one conversation, or one job. It has an id, an owner and a log.

- The **id** is chosen by the client. Make it hard to guess, such as a UUID.
- The **owner** is whose session it is, such as a user `u1` or a channel
  `slack:C123`. It is set by the first message and never changes. The owner's
  sign-ins are the ones the session uses.
- The **log** is every event, in order. It is the truth: everything else is
  built from it.

## History and branches

A session's history is a tree of **nodes**. A node is a message, or a change of
config. Nodes never change.

A **branch** is a line through the tree, with a name. `main` is the one clients
talk to. A branch points at its **tip**, its last node. Its **path** is the
nodes from the root to the tip: what the model sees.

```text
root ─ user ─ assistant ─ user ─ assistant      main
                    └──── user ─ assistant      retry
```

A **fork** starts a new branch at an existing node. A **reset** points a branch
at another node. Nothing is deleted. So editing a message, retrying an answer
and running a subagent are all branches of one session.

## Calls

All work is calls: a model call, a tool call, a subagent. A call has a **kind**,
which says what runs it, and a body.

Calls nest. A call runs under the request its branch was working on, and closing
a call cancels everything under it. So stopping a turn stops its model call, its
tool calls and its subagents.

Every call closes exactly once, with an outcome: `ok`, `error`, `cancelled` or
`timed_out`.

## Requests and turns

A **request** is a call to a branch: "work on this". A message you send to
`main` is a request, and is also called a **turn**. A branch works on one
request at a time. Others wait in its queue, oldest first.

## Workers

A branch's **worker** decides what it does next. Each time something happens,
such as a model answering or a tool closing, the branch makes a **decision**
call, and its worker answers with actions: append a node, call the model, call a
tool, finish the request.

The built-in worker, `default`, runs an agent: it calls the model, runs the
tools the model asks for, and answers. You can write your own in any language,
as an HTTP endpoint. See [Workers](./50-workers.md).

## Executors

An **executor** runs calls of one kind. subs has executors for `model`, `mcp`
and `files`. A tool of your own runs on an executor you serve. See
[Tools](./60-tools.md).

## What the engine does not do

The engine stores and runs. The worker decides. The engine adds no text the
model reads, and changes no message. The model sees exactly what is on the
branch's path, with the branch's config.
