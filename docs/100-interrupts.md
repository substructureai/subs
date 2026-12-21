---
title: Interrupts
group: Building agents
---

An interrupt asks a person something, and waits for the answer. It is a call of
kind `interrupt` that a [worker](./50-workers.md) makes. No executor runs it. A
client answers by closing it.

The default worker never makes one. A worker of your own does, such as to ask
before a tool runs. The
[worker examples](https://github.com/substructureai/substructure/tree/main/examples/worker-node)
turn each of the model's tool calls into an interrupt:

```json
{"type": "call", "id": "ask-call_01", "kind": "interrupt", "branch": "main", "from": "n7",
 "body": {"name": "get_time", "arguments": {"timezone": "Asia/Tokyo"}, "tool_call_id": "toolu_01", "kind": "get_time"}}
```

The body is the question. Its shape is up to the worker and its clients.

## Answering

The client sees the call on the [event stream](./240-events.md), as a
`call.opened` event of kind `interrupt`, and closes it:

```sh
curl localhost:4000/sessions/s1 -H 'content-type: application/json' -d '{
  "type": "close", "call": "ask-call_01", "outcome": "ok", "body": {"approved": true}
}'
```

The close's body is the answer. The worker hears it in its next decision.

## Asking before a tool call

An interrupt whose body has a `tool_call_id` asks about that tool call. The
default worker reads its close this way:

- Closed `ok`, it answers nothing. The worker makes the call itself, and the
  default worker waits for the call's result.
- Closed any other way, it is the tool call's result: the call is refused with
  the close's `message`.

```json
{"type": "close", "call": "ask-call_01", "outcome": "error", "body": {"message": "Not now."}}
```

The model reads `Not now.` as the result of `get_time`.

This works in [code mode](./67-code-mode.md) too. A script's calls are in the
proposal, and a refused one throws in the script.

## Waiting

- A waiting interrupt costs nothing. It survives a restart, and can wait for
  days.
- The branch waits while it is open, as for any call.
- Stopping the turn cancels it.
- A `deadline` on the call closes it `timed_out` when it passes.
