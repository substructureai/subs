---
title: Retries and timeouts
group: Running it
---

Each kind of call retries in its own way. When retries run out, the call closes
`error` with `{message}`, and the worker decides what happens next.

| Call | Retried when | Tries | Bound |
| --- | --- | --- | --- |
| Model | The provider answers 408, 429 or 5xx, is unreachable, or cuts the stream off | `retries` more, 3 unless set | Waits at most `max_retry_wait`, 60 s, between tries. Fails after `stream_timeout`, 300 s, of silence. |
| Remote worker | A connection error or 5xx | 3 more, after 0.2, 0.4 and 0.8 s | `timeout` for the whole decision, 60 s unless set |
| Remote executor | A connection error or 5xx | 3 more, after 0.2, 0.4 and 0.8 s | `timeout`, 10 minutes unless set, or the call's deadline if sooner |
| MCP | A dropped connection is opened again | | `timeout` for connecting and listing, 10 s unless set |

A model call that answers with nothing is tried once more. One that is cut off
is not, as the same request would likely be again:

| The model | What happens |
| --- | --- |
| Uses `max_tokens` before it says anything | The call fails with `code` `output_limit`, and the turn with it. |
| Is cut off in its text | The answer is kept, with `truncated: true`. |
| Is cut off in a tool call | The call does not run, and the model is told. If its next answer is cut off in a call too, the turn fails. |
| Is stopped by the provider's safety filter | The call fails, and the turn with it. |

A model call waits as long as the provider asks, up to `max_retry_wait`, or else
backs off from 0.5 s, doubling.

A failed decision fails its request with the reason, such as `worker files
answered 500 Internal Server Error`. No secrets, URLs or bodies go in a reason.

## Deadlines

Any call can have a `deadline`, in milliseconds since the epoch. Once a second,
calls past theirs close `timed_out`, with everything under them.

```json
{"type": "send", "id": "turn-9", "kind": "branch", "branch": "main", "deadline": 1797780000000, "body": {…}}
```

## Restarts

A call open when subs stops runs again when it starts. See
[Durability](./200-durability.md).

## Errors the worker can act on

A failed call's body is `{"message": …, "code"?: …}`. `code` is there only for a
failure a worker may act on. So far there is one: `context_overflow`, a model
request too long for the model, which the default worker answers by
[compacting](./85-compaction.md). An MCP error also carries the server's own
`mcp: {code, data}`.
