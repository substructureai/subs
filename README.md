# subs
[substructure.ai](https://substructure.ai)

> Pre-1.0: APIs and the wire protocol can change between releases.

`subs` runs AI agents as durable sessions. It is one binary, and keeps
everything in SQLite.

Declare agents in a config file. subs calls the model, runs MCP tools, signs
each user in to the servers they use, keeps every step, and picks up where it
left off after a restart. To change how an agent works, answer an HTTP request
in any language.

## Get started

```sh
curl -fsSL https://subs.dev/cli.sh | bash
```

```toml title="subs.toml"
database = "sessions.db"
port = 4000

[llm.claude]
provider = "anthropic"

[mcp.deepwiki]
url = "https://mcp.deepwiki.com/mcp"

[agent.default]
llm = "claude"
model = "claude-sonnet-5-5"
system = "You answer questions about open source code."
mcp = ["deepwiki"]
```

```sh
export ANTHROPIC_API_KEY=sk-ant-...
subs serve
```

```sh
curl localhost:4000/sessions/s1 -H 'content-type: application/json' -d '{
  "type": "send", "id": "turn-1", "kind": "branch", "branch": "main",
  "owner": "me", "body": {"agent": "default", "content": "How does tokio schedule tasks?"}
}'
curl -N 'localhost:4000/sessions/s1/events?since=0' -H 'accept: text/event-stream'
```

Or chat from a terminal with [`examples/chat.mjs`](./examples/chat.mjs).

## What it does

- **Durable.** Every step is in a log before it runs. A restart runs open calls
  again, and the prompt cache holds.
- **Branches.** A session's history is a tree. Edit a message, retry an answer
  or run a subagent on a branch. Nothing is deleted.
- **MCP.** Tools from MCP servers, with the deployment's keys or each user's own
  sign-in: OAuth 2.1, refreshed and revoked for you.
- **Any model.** Anthropic, OpenAI, and anything that speaks OpenAI's API, with
  each call's tokens and cost recorded.
- **Subagents** that block or run in the background, **compaction** when the
  context fills, **tool search** over many tools, and **files** the model reads
  in parts.
- **Your own worker.** An HTTP endpoint, in any language, that sees what the
  built-in agent would do and changes it: add tools, ask a person first, route
  models.
- **Client tools** that run in the browser, and **interrupts** that wait days for
  a person.

## Parts

| Crate | What it is |
| --- | --- |
| [`substructure`](./crates/substructure) | Actors: history, branches, calls, decisions and the log. Knows nothing of AI. |
| [`substructure-host`](./crates/substructure-host) | Runs actors on SQLite, and serves them over HTTP. |
| [`substructure-agent`](./crates/agent) | AI agents as actors: models, MCP, sign-ins, the default worker. |
| [`subs`](./crates/subs) | The CLI: `subs serve`, `subs connect` and `subs session`. |

## Run it

- [Self-hosting](./docs/180-self-hosting.md): Docker, a Linux service, backups.
- [Examples](./examples): MCP, sign-ins, subagents, client tools, and workers
  in Node, Python and Go.
- [Docs](./docs): every page.

The install script verifies the release checksum and installs to
`~/.local/bin`. Set `SUBS_INSTALL_DIR` to install elsewhere and `SUBS_VERSION`
to pin a release. Images are at `ghcr.io/substructureai/substructure`.

To turn a sandbox into an MCP server, see
[mcpd](https://github.com/substructureai/mcpd).

## License

[MIT](./LICENSE)
