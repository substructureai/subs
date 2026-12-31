---
title: Toolsets
group: Building agents
---

A toolset is tools and volumes under one name. Agents use it by name, and so does
any MCP client, such as Claude Code: subs serves each toolset as an MCP server.

```toml title="subs.toml"
[mcp.crm]
url = "https://crm.example.com/mcp"
description = "Customers and their orders."

[volume.shop]
url = "https://api.github.com/repos/acme/shop/tarball/{ref}"
bearer_token = { env = "GITHUB_TOKEN" }

[toolset.support]
description = "Look an order up before answering about it."
mcp = ["crm"]
volumes = ["shop"]

[agent.support]
llm = "claude"
model = "claude-sonnet-5-5"
toolsets = ["support"]
```

## Destructive tools

A toolset leaves out its servers' destructive tools. To have them too:

```toml
[toolset.support_admin]
mcp = ["crm"]
allow_destructive = true
```

A tool is destructive unless its server says it is not, with MCP's
[annotations](https://modelcontextprotocol.io/specification/latest/schema):
`readOnlyHint: true` or `destructiveHint: false`. One with no annotations is
destructive. So a toolset can have tools that add things, and it is only as safe
as what its servers say.

An agent's own `mcp` servers give it all their tools. A server in both `mcp` and a
toolset does too.

## From an MCP client

The toolset is at `/toolsets/NAME/mcp`, over streamable HTTP. `owner` says whose
[sign-ins](./45-sign-ins.md) it uses:

```sh
claude mcp add --transport http support \
  "https://agents.example.com/toolsets/support/mcp?owner=u1" \
  --header "Authorization: Bearer $SUBS_API_KEY"
```

The client has the servers' tools, each under its server's name and its own, such as
`crm_find_customer`, so two servers can have tools of one name. It has `file_list`,
`file_read`, `Grep`, `file_history` and `file_diff` for the volumes, each call of
which names its `volume`. It can't edit a volume. Its instructions are the
`description` of the toolset, then of each server and volume. Claude Code reads the
first 4,096 characters of them.

A server whose tools can't be listed, such as one the owner has not signed in to,
is left out, and subs logs why.

The key is the deployment's: whoever holds it acts for every owner. For people to
use a toolset with no key, and no `owner`, let them [log in](./195-login.md). See
[Authentication](./190-auth.md). With no `api_key`, a toolset answers only at
`localhost` and `127.0.0.1`.

## Sessions

A toolset can read the conversations people have with your agents, to check an
answer with another model, say. Name the owners whose sessions they are:

```toml
[toolset.support]
mcp = ["crm"]
sessions = ["support-bot"]
```

`session_read` shows a session's requests, what was said, the calls made, the files
saved, and any call in full. The file tools read those files, with the session's id as
`volume`. It takes a session's id, and nothing lists them, so **whoever has a
session's id can read it**. Show an id only to those who may.

It is a tool like any other, of a server built in named `sessions`: an agent with
the toolset has it too, and each read is a call on the log of who read.

## What is logged

Each call is a call on the log, as an agent's are, in one session for each owner
and toolset, `toolset:local:NAME:OWNER`:

```sh
subs session show toolset:local:support:u1
```

A call whose client goes away is cancelled.
