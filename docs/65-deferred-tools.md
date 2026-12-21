---
title: Deferred tools
group: Building agents
---

An agent with many MCP servers has hundreds of tools. Sending them all costs
tokens on every call. With `defer`, the model is sent none of them. It searches
for what it needs.

```toml title="subs.toml"
[agent.default]
llm = "claude"
model = "claude-sonnet-5-5"
mcp = ["github", "linear", "sentry", "notion"]
defer = true
```

The model gets two tools instead:

- `tool_search` takes `{query}`. It finds the 5 deferred tools with the most of
  the query's words in their name, their server's name or their description,
  and gives each one's name, description and schema. So `github` finds the
  `github` server's tools.
- `call_tool` takes `{name, arguments}`, and runs a deferred tool.

It works the same on every provider and model. No provider's own tool search is
used.

subs answers a search itself, in the same decision. The search is still a call
on the log, of kind `tool_search`, opened and closed at once, so a trace shows
it as a step.

`defer` is all or nothing for the config's MCP servers. A client's own tools,
and the worker's (`read_attachment`, `subagent`), are always sent.

## The prompt cache

The tools sent never change while tools are found and called, so the prompt
cache holds. `tool_search` and `call_tool` are offered from the first call.

## Calls

A `call_tool` call runs as a call to the tool it names, of that tool's kind, so
its executor sees an ordinary tool call. The arguments are checked against the
named tool's schema first.

`call_tool` refuses, and runs nothing, for:

- a tool that is sent, not deferred: call it directly;
- a name that is no tool of the branch;
- arguments that are not an object.

## Known limits

The search matches words in names, server names and descriptions, not argument
names. A
worker can offer its own search, such as one by embeddings, under its own name.
