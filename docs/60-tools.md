---
title: Tools
group: Building agents
---

A tool is a name, a description and a JSON Schema for its arguments, and a
**kind**: which executor runs it.

```json
{"name": "get_time", "description": "The time now in a time zone.",
 "input_schema": {"type": "object", "properties": {"timezone": {"type": "string"}}, "required": ["timezone"]},
 "kind": "get_time"}
```

The model is sent the name, the description and the schema. The kind decides
where a call goes:

| Kind | Who runs it |
| --- | --- |
| `mcp` | The MCP server the tool came from. See [MCP servers](./40-mcp.md). The [file tools](./90-files.md) are one built in, named `files`, and [reading sessions](./95-toolsets.md#sessions) is another, `sessions`. |
| `branch` | A subagent. See [Subagents](./80-subagents.md). |
| `client` | The client, which closes the call. See [Client tools](./150-client-tools.md). |
| Any other | The `[executor.KIND]` you serve. |

Before the default worker runs a call, it checks the arguments against the
schema. If they don't match, nothing runs, and the model reads why.

## A tool of your own

Serve an executor, name it in `subs.toml`, and add the tool to the config with
a [worker](./50-workers.md):

```toml title="subs.toml"
[executor.get_time]
url = "https://my-app.example.com/get_time"
bearer_token = { env = "TOOLS_TOKEN" }
```

subs POSTs each call:

```json
{"session": "s1", "owner": {"tenant": "local", "id": "u1", "connections": {…}},
 "call": {"id": "call_01", "kind": "get_time", "branch": "main", "from": "n7", …},
 "body": {"name": "get_time", "arguments": {"timezone": "Asia/Tokyo"}, "tool_call_id": "toolu_01"},
 "attempt": 1}
```

The executor answers with how the call closes:

```json
{"outcome": "ok", "body": "Sunday 20 December 2026, 23:26:22 JST"}
```

```json
{"outcome": "error", "body": {"message": "Mars/Olympus is not a time zone."}}
```

The body is text, or a list of text and file parts. Text over `max_text_part`
is kept as a file.

- **Retries.** Connection errors and 5xx are tried again 3 times. `timeout`,
  `10m` unless set, bounds it all; past it, the call closes `timed_out`.
- **Restarts.** A call open when subs stopped runs again on start, with the
  same `call.id` and a higher `attempt`. Use the id to avoid doing a side effect
  twice.
- **Progress.** A long call can show progress while it runs:
  `POST /sessions/{s}` with `{"type": "progress", "call": "call_01", "body": …}`.
  Progress is shown live and stored nowhere.
- **The session.** An executor can read the session over the
  [API](./250-api.md), such as the path its call was made from, `call.from`.

## Tools that take a while

A call can stay open as long as it needs. A tool whose kind has no executor is
never sent anywhere: its call waits until something closes it with
`{"type": "close", "call", "outcome", "body"}`. A job queue, a webhook or a
person can close it later. The branch waits meanwhile, and stopping the turn
cancels the call.

## Results

A result from outside the worker holds text and files only. Any other part
makes it a failed result that says why. An error close is a failed result. The
model reads it and goes on.
