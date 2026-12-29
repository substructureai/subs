---
title: Agents
group: Building agents
---

An agent is a model, its instructions and its tools. In subs it is a **config**,
kept on the session's path.

## Presets

A preset in `subs.toml` gives a config a name:

```toml title="subs.toml"
[agent.support]
llm = "claude"
model = "claude-sonnet-5-5"
system = "You answer questions about our product."
mcp = ["docs", "linear"]
effort = "medium"
```

A request names it with `agent`. The first request to a session must give a
config, with `agent`, `config` or both:

```json
{"agent": "support", "content": "How do I reset my password?"}
```

| Field | What it is |
| --- | --- |
| `llm`, `model` | The `[llm.NAME]` block and the model on it. Give both or neither. |
| `system` or `system_file` | The system text, or a file holding it, beside `subs.toml`. A list of files is joined in order. |
| `mcp` | The [MCP servers](./40-mcp.md) whose tools it has. |
| `volumes` | The volumes from outside it can use, such as a repository's code. See [Volumes](./90-files.md#volumes-from-outside). |
| `defer` | `true` sends none of their tools, and offers [tool search](./65-deferred-tools.md). |
| `codemode` | `true` gives the model one tool, `run_code`, whose scripts call the rest. See [Code mode](./67-code-mode.md). |
| `effort` | The provider's reasoning effort, such as `low` or `high`, sent as written. |
| `max_tokens` | The most the model writes in one answer. Unset, the model's most. |
| `cache_ttl` | The prompt cache's lifetime, such as `5m` or `1h`. |
| `subagents` | The agents it can hand work to. See [Subagents](./80-subagents.md). |
| `worker` | The worker that decides for it. `default` unless given. See [Workers](./50-workers.md). |
| `max_attachment_in_context`, `max_result_in_context` | A user's text file, or a tool's result, larger than this, in bytes, is named, not shown, to read with `file_read`. See [Files](./90-files.md). |
| `attachments_dir`, `results_dir` | Where files are saved in the session's volume. See [Files](./90-files.md). |
| `send_files` | `true` lets the model send the person a file. See [Files](./90-files.md#sending-a-file). |
| `max_depth` | How deep subagents may nest. 2 unless given. |
| `max_model_calls` | The most times one request asks the model, so it can't go on forever. |
| `compact_at`, `compaction` | When and how to [compact](./85-compaction.md). |

## The config is on the path

A request's config is expanded, and what it changes is appended to the branch as
a node. Later model calls read it from the path, and nothing else:

- A preset edited in `subs.toml` changes no running session until a request
  names it again.
- A restart changes nothing.
- The same config gives the same request bytes, so the prompt cache holds.

## Naming an agent again

A request that names an agent gets it as it is now: the preset replaces the
session's config, and its servers' tools are listed again. If nothing changed,
nothing is appended.

So a client chooses when its sessions follow `subs.toml`. Name the agent in
every request, and an edit reaches a session with its next message. Name it only
in the first, and the session stays as it started.

- A request already running keeps the config it started with.
- A `config` given earlier in the session, a client's tools included, is dropped.
  To keep it, give it again beside `agent`.
- A session keeps the `worker` it started with.
- A model reads the whole conversation again after `system` or the tools change,
  at its full price if its cache was still warm.

## Changing a config

A request's `config` is a patch over the path's config (a JSON Merge Patch).
With `agent` too, it is a patch over the preset.

```json
{"config": {"effort": "low"}, "content": "Quick one: what's 2 + 2?"}
```

```json
{"config": {"llm": "gpt", "model": "gpt-5.2"}, "content": "Try this on GPT."}
```

A request with no `content` only changes the config, and ends with the config as
it now is.

Changing `system` or the tools costs the prompt cache. On models that bind
reasoning to the prompt, earlier reasoning is no longer sent. Changing `effort`
keeps both.

A request is checked before anything is appended. An unknown preset or field, a
`max_tokens` over what the model writes, or a `cache_ttl` the model does not
take, refuses it with why.

## Message content

`content` is text, or a list of parts:

```json
{"content": [
  {"type": "text", "text": "What does this say?"},
  {"type": "blob", "hash": "2cf24d…", "size": 52311, "mime": "image/png", "name": "screen.png"}
]}
```

A file is uploaded first, with `POST /blobs`. See [Files](./90-files.md).
