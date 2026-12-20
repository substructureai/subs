---
title: Client tools
group: Frontends
---

A client tool runs in the client: the browser, an app, a terminal. The client
offers it, and answers each call to it.

## Offering tools

A request's `config.tools` is the client's whole list of tools:

```json
{"type": "send", "id": "tools-1", "kind": "branch", "branch": "main", "owner": "u1",
 "body": {"agent": "default", "config": {"tools": [{
   "name": "local_time",
   "description": "The time and time zone where the user is.",
   "input_schema": {"type": "object", "properties": {}}
 }]}}}
```

A tool with no `kind` is `client`. Every tool a client offers must be. The list
replaces the client's earlier one, and the server's tools stay as they are. A
name another tool has refuses the request.

To keep the prompt cache when the tools change, offer them in
`config.deferred`, so the model finds them with
[tool search](./65-deferred-tools.md).

## Answering calls

When the model calls one, its call waits until the client closes it. Watch the
[event stream](./240-events.md) for a `call.opened` event of kind `client`:

```json
{"type": "call.opened", "call": {"id": "call_01", "kind": "client", "branch": "main", …},
 "body": {"name": "local_time", "arguments": {}, "tool_call_id": "toolu_01"}}
```

Close it with the result: text, or a list of text and file parts.

```json
{"type": "close", "call": "call_01", "outcome": "ok", "body": "20/12/2026, 21:32 (Asia/Bangkok)"}
```

An `error` close, with `{"message": …}`, is a failed result. The model reads it
and goes on.

The [client-tool example](https://github.com/substructureai/substructure/tree/main/examples/client-tool)
does this in 50 lines of Node.

## Notes

- The tools stay on the path. They survive compaction and reach copies of the
  agent.
- Stopping the turn cancels a waiting call.
- A call can wait as long as it needs. Nothing times it out unless it has a
  deadline.
