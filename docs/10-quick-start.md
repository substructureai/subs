---
title: Quick start
group: Getting started
---

Run an agent on your machine. You write one config file and run one command.

## Install

```sh
curl -fsSL https://subs.dev/cli.sh | bash
```

`subs` is one binary. It is the server, and it keeps every session in one SQLite
file.

## Write a config

```toml title="subs.toml"
database = "sessions.db"
port = 4000

[llm.claude]
provider = "anthropic"

[agent.default]
llm = "claude"
model = "claude-sonnet-5-5"
system = "You are a helpful assistant."
```

`[llm.claude]` says where model calls go. `[agent.default]` is a preset: the
model, the system text and the tools a session starts with.

## Serve it

```sh
export ANTHROPIC_API_KEY=sk-ant-...
subs serve
```

The file holds no keys. The `anthropic` provider reads `ANTHROPIC_API_KEY`.

## Talk to it

Send a message. This starts session `s1`, owned by `me`:

```sh
curl localhost:4000/sessions/s1 -H 'content-type: application/json' -d '{
  "type": "send", "id": "turn-1", "kind": "branch", "branch": "main",
  "owner": "me", "body": {"agent": "default", "content": "Hello!"}
}'
```

Watch it work. Each line is an event, and the model's text streams as
`progress`:

```sh
curl -N 'localhost:4000/sessions/s1/events?since=0' -H 'accept: text/event-stream'
```

The turn ends with a `call.closed` event for `turn-1`. Its body is the answer.

Send the next message with a new id. It needs no `agent`: the session keeps its
config.

```sh
curl localhost:4000/sessions/s1 -H 'content-type: application/json' -d '{
  "type": "send", "id": "turn-2", "kind": "branch", "branch": "main",
  "body": {"content": "What did I just say?"}
}'
```

For a chat in the terminal, the repo's [`examples/chat.mjs`](https://github.com/substructureai/substructure/blob/main/examples/chat.mjs)
does this for you: `node chat.mjs`.

## Next

- [How it works](./20-how-it-works.md): sessions, branches, calls and workers.
- [MCP servers](./40-mcp.md): give the agent tools.
- [Self-hosting](./180-self-hosting.md): run it for real.
