---
title: Protocol
group: Reference
---

What subs sends a remote [worker](./50-workers.md) or
[executor](./60-tools.md), and what each answers. All of it is JSON over HTTP
POST, with the `bearer_token` and `http_headers` of its block.

## Worker

### Request

```json
{
  "session": "s1",
  "owner": {"tenant": "local", "id": "u1", "connections": {}},
  "decision": {"branch": "main", "current": "turn-1", "since": 48, "until": 51},
  "branch": {"tip": "n9", "worker": "ask", "state": null},
  "current_since": 31,
  "events": [],
  "proposal": [],
  "proposal_error": "…"
}
```

| Field | What it is |
| --- | --- |
| `session`, `owner` | The session and its owner. `owner.connections` are the owner's [sign-ins](./45-sign-ins.md), read when sent. |
| `decision` | The branch to decide for, its current request, and the range of the log this decision covers. |
| `branch` | The branch's tip, worker and state, read when sent. |
| `current_since` | Where the current request opened in the log, or `null`. |
| `events` | The [events](./240-events.md) from `since` to `until` that concern the branch. |
| `proposal` | The default worker's actions, or `null` with `proposal_error`. |

A worker that keeps nothing reads the request's earlier events with
`GET /sessions/{s}/events?since={current_since}&until={since}&branch={branch}`.

### Reply

```json
{"actions": [], "state": {}}
```

`actions` are applied together, or not at all: one that is refused fails the
decision with why. `state` replaces the branch's; leave it out to keep it.

### Actions

```json
{"type": "append", "id": "n10", "body": {"role": "assistant", "content": [{"type": "text", "text": "Hi."}]}}
{"type": "call", "id": "c1", "kind": "model", "branch": "main", "from": "n10", "body": {"cache_key": "s1"}}
{"type": "send", "id": "c2", "kind": "branch", "branch": "other", "body": {"content": "…"}}
{"type": "close", "call": "turn-1", "outcome": "ok", "body": {}}
{"type": "fork", "branch": "b2", "tip": "n4", "worker": "default"}
{"type": "reset", "branch": "main", "tip": "n4"}
```

- `call` waits for the call: it runs under the current request, its close wakes
  the branch, and closing the request cancels it. `send` does not wait.
- `from` is the node the call was made from. A reset that takes it off the path
  cancels the call. A model call renders the path to `from`.
- `call` and `send` take an optional `deadline`, in ms since the epoch, and
  `trace`, an outside trace context.
- `outcome` is `ok`, `error`, `cancelled` or `timed_out`. A failed close's body
  is `{"message", "code"?}`.
- `fork` with `"tip": null` starts an empty branch. A fork of a branch that
  exists does nothing if the branch is at that tip with that worker, and is
  refused otherwise.

### Nodes

A node's body is a message or a config.

```json
{"role": "user", "content": [{"type": "text", "text": "Hi"}]}
{"role": "assistant", "content": [{"type": "text", "text": "…"}, {"type": "tool_call", "id": "toolu_01", "name": "get_time", "arguments": "{\"timezone\":\"Asia/Tokyo\"}"}], "tokens": 15}
{"role": "tool", "tool_call_id": "toolu_01", "content": [{"type": "text", "text": "23:26 JST"}]}
{"role": "tool", "tool_call_id": "toolu_02", "error": true, "content": [{"type": "text", "text": "The person said no."}]}
{"config": {"effort": "low"}}
```

| Part | Fields |
| --- | --- |
| `text` | `text`; or `blob` and `size` for text kept as a blob |
| `tool_call` | `id`, `name`, `arguments`: the exact JSON text the model sent |
| `reasoning` | `provider`, `block`, `binding?`: sent back only to that provider, unchanged |
| `blob` | `hash`, `size`, `mime`, `name?`, `shown?`: `false` leaves it out of what the model is sent |

A config node is a JSON Merge Patch over the path's config. The path's config
is the patches applied in order:

```js
const merge = (target, patch) => {
  if (patch === null || typeof patch !== "object" || Array.isArray(patch)) return patch;
  const out = target && typeof target === "object" && !Array.isArray(target) ? { ...target } : {};
  for (const key in patch) patch[key] === null ? delete out[key] : (out[key] = merge(out[key], patch[key]));
  return out;
};
let config = null;
for (const node of path) if ("config" in node.body) config = merge(config ?? {}, node.body.config);
```

A config's `tools` are `{name, description, input_schema, kind, server?}`.

### Calls the default worker makes

| Kind | Body |
| --- | --- |
| `model` | `{cache_key?}` |
| `mcp` | `{server, name, arguments, tool_call_id}`, or `{server, method: "tools/list"}` |
| `files` | `{name, arguments, tool_call_id}`, opened and closed by the worker at once |
| `branch` | A subagent's request: `{content, depth, agent?, config?, tool_call_id?, background?}` |
| Your kind | `{name, arguments, tool_call_id}` |

## Executor

### Request

```json
{
  "session": "s1",
  "owner": {"tenant": "local", "id": "u1", "connections": {}},
  "call": {"id": "c1", "kind": "get_time", "branch": "main", "maker": "main", "parent": "turn-1", "root": "turn-1", "from": "n9", "deadline": null},
  "body": {"name": "get_time", "arguments": {"timezone": "Asia/Tokyo"}, "tool_call_id": "toolu_01"},
  "attempt": 1
}
```

`attempt` counts from 1. A call run again after a restart has the same
`call.id`.

### Reply

```json
{"outcome": "ok", "body": "23:26 JST", "attributes": {}}
```

`body` is text, or a list of text and blob parts. `attributes` are stored with
the close, such as your own cost or timing.

## Failures

For both: a non-2xx status, a timeout or a reply that can't be read fails the
call with a short reason. Connection errors and 5xx are tried again 3 times,
after 0.2, 0.4 and 0.8 s. A reply is at most `max_blob`. Redirects are not
followed.
