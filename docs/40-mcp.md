---
title: MCP servers
group: Building agents
---

An agent gets tools from [MCP](https://modelcontextprotocol.io) servers. Declare
each server once, and list it in the presets that use it.

```toml title="subs.toml"
[mcp.deepwiki]
url = "https://mcp.deepwiki.com/mcp"
description = "Answers questions about public GitHub repositories."

[agent.default]
llm = "claude"
model = "claude-sonnet-5-5"
mcp = ["deepwiki"]
```

The model sees each tool under the server's own name for it. Two tools with one
name, from two servers, refuse the request with both sources named.

## Keys

A server is reached in one of three ways:

| How | Config | Whose |
| --- | --- | --- |
| The deployment's key | `bearer_token` or an `authorization` header | Every session's |
| The owner's sign-in | Nothing: subs finds that the server uses OAuth | Each owner's own. See [Sign-ins](./45-sign-ins.md). |
| No key | Nothing | Everyone's |

```toml
[mcp.jira]
url = "https://jira.example.com/mcp"
bearer_token = { env = "JIRA_TOKEN" }

[mcp.search]
url = "https://search.example.com/mcp"
http_headers = { "X-API-Key" = { env = "SEARCH_KEY" } }
```

Keys are read when the server starts, and never enter a session's log. A server
whose key is not set stays defined, and a session that uses it fails with why.

## What the model is told

After the system text, the model is sent a section that says what each server
is for:

```text
MCP servers:
- deepwiki: Answers questions about public GitHub repositories.
```

The text is the server's `description` if set, or else the instructions the
server gave when it connected. A server with neither is left out.

## When the tools are listed

The tools are listed when a request gives a config that names the tools: the
first request, or one with `agent`, `mcp` or `defer`. They are kept on the path
from then on. A server's new tools reach a session only through such a request:
a client that [names the agent](./30-agents.md#naming-an-agent-again) in every
request gets them with its next one.

subs lists through a cache. It keeps a list for the `ttlMs` the server sent with
it, and drops it when the server says the list changed.

When a server can't be listed, subs uses the last list it had from it since it
started. With none, or if the server refused its key or sign-in, the server is
left out of that request's tools, and the session goes on without it.

## Settings

| Key | What it is |
| --- | --- |
| `url` | The server's streamable HTTP endpoint. |
| `bearer_token` | A secret, sent as `Authorization: Bearer`. |
| `http_headers` | Headers for every request. Each value is text or a secret. |
| `timeout` | For connecting and listing. `10s` unless given. |
| `description` | What the model is told the server is for. |
| `oauth` | The app subs signs in as, for a server that takes only registered apps. See [Sign-ins](./45-sign-ins.md). |

## Annotations

A tool keeps the `annotations` its server gave, such as `readOnlyHint` and
`destructiveHint`, in the config. The model is not sent them. A
[worker](./50-workers.md) reads them, such as to ask a person before a tool
that changes things runs.

To give an agent only the tools that are not destructive, use a
[toolset](./95-toolsets.md).

## Tool results

A tool's result is everything the server sent: text, and images, audio and
resources as files. A text over `max_text_part`, 16 KB unless set, is kept as a
file so the log stays small. What the model is shown of it is the worker's
choice. See [Files](./90-files.md).

A tool call that the server answers with an error is a failed result. The model
reads it and goes on.
