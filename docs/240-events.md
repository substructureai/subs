---
title: Events
group: Reference
---

A session's log is six kinds of event. Each carries its time, `at`, in ms since
the epoch, and its position is its place in the log, from 0.

```text
call.opened      {at, call, body}
call.dispatched  {at, call, attempt}
call.closed      {at, call, outcome, body?, attributes?, by?}
node.appended    {at, node, branch, by}
branch.forked    {at, branch, tip, worker, by}
branch.reset     {at, branch, tip, by}
```

| Event | Means |
| --- | --- |
| `call.opened` | A call started. Its body is here and nowhere else. |
| `call.dispatched` | subs sent it to its executor. One for each attempt. |
| `call.closed` | It closed: `ok`, `error`, `cancelled` or `timed_out`, with a body and attributes such as token counts. |
| `node.appended` | A branch grew by a node, `{id, parent, depth, body}`. |
| `branch.forked` | A branch started at a node, or empty with `tip: null`. |
| `branch.reset` | A branch was pointed at another node. |

`by` is the decision that caused it, or `null` for an action from outside.

Every call event carries the whole call:

```json
{"id": "c1", "kind": "model", "branch": "main", "maker": "main", "parent": "turn-1",
 "root": "turn-1", "cause": null, "from": "n9", "trace": null, "deadline": null}
```

| Field | What it is |
| --- | --- |
| `kind` | What runs it: `model`, `mcp`, `branch`, `decide`, `interrupt`, `client`, or yours. |
| `branch` | The branch it works on. A `branch` call is a request to this branch. |
| `maker` | The branch that made it, or `null` from outside. |
| `parent` | The request it runs under. Closing the parent cancels it. |
| `root` | The first call of its tree. Use it as a trace id. |
| `from` | The node it was made from. |

## Reading a turn

A turn is a `branch` call to `main` with `maker: null`. Under it:

- `decide` calls: the worker's decisions.
- `model` calls: each closes with the model's message, and its token counts and
  cost in `attributes`.
- tool calls, of their kind, closing with the result.
- `branch` calls to other branches: subagents and summaries.

The turn's own `call.closed` holds the answer, or `{message}` if it failed.

## The stream

`GET /sessions/{s}/events` with `Accept: text/event-stream` sends every event
from `since`, then each new one as it happens. Each event's SSE `id` is its
position. Reconnect with `Last-Event-ID` and nothing is missed or repeated.

```text
id: 12
data: {"type":"call.opened","at":1797776763309,"call":{…},"body":{…}}

event: progress
data: {"call":"c1","body":{"text":"It is "}}
```

**Progress** is live and stored nowhere. It has no id. A model call sends:

| Body | Means |
| --- | --- |
| `{"text": …}` | Text the model wrote. |
| `{"reasoning": …}` | Reasoning the provider shows. |
| `{"tool_call": {"id", "name", "arguments"}}` | More of the text of a tool call's arguments. |
| `{"restart": true}` | The call is being tried again. Drop what it streamed. |

An executor's progress is whatever it sends.

A comment line is sent every 15 seconds while the stream is quiet. A subscriber
more than 1,000 updates behind has its stream ended, and reconnects from its
last position.

## Traces

The log maps onto OpenTelemetry with nothing added. A call is a span, its kind
the name, `root` the trace id, and `parent` the parent span. `call.opened` and
`call.closed` are its start and end, the outcome its status and the
attributes its attributes. Node and branch events are span events.
