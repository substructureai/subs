# Examples

Each example is a `subs.toml`, and some add a small program. Run each from its
own folder. Install the CLI first:

```sh
curl -fsSL https://subs.dev/cli.sh | bash
```

| Example | What it shows |
| --- | --- |
| [basic](./basic) | One agent, and a chat with it. |
| [mcp](./mcp) | An agent with an MCP server's tools. |
| [sign-in](./sign-in) | Each owner signs in to MCP servers with their own account. |
| [deferred-tools](./deferred-tools) | Many tools, found with `tool_search` instead of sent. |
| [subagents](./subagents) | An agent that hands work to another. |
| [client-tool](./client-tool) | A tool that the client runs. |
| [worker-node](./worker-node), [worker-python](./worker-python), [worker-go](./worker-go) | A worker of your own: a tool it runs, and a person's approval before each tool call. |
| [docker](./docker) | subs in a container, behind Caddy for HTTPS. |

[`chat.mjs`](./chat.mjs) chats with an agent from a terminal. It needs Node 22 or
later and nothing else:

```sh
node ../chat.mjs
```
