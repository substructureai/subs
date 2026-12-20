# mcp

An agent with the tools of [DeepWiki](https://deepwiki.com)'s public MCP
server, which needs no key.

```sh
export ANTHROPIC_API_KEY=sk-ant-...
subs serve
node ../chat.mjs
```

Ask it something like "How does tokio's scheduler steal work?".

A server that takes the deployment's own key gets it from `bearer_token` or
`http_headers`. Every session uses it. See the commented `[mcp.jira]`.
