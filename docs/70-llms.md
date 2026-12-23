---
title: LLMs
group: Building agents
---

An `[llm.NAME]` block says where model calls go. A preset names a block and a
model on it.

```toml title="subs.toml"
[llm.claude]
provider = "anthropic"

[llm.gpt]
provider = "openai"

[llm.openrouter]
provider = "openai"
base_url = "https://openrouter.ai/api/v1"
bearer_token = { env = "OPENROUTER_API_KEY" }

[agent.default]
llm = "claude"
model = "claude-sonnet-5-5"
```

## Providers

| `provider` | API | Key |
| --- | --- | --- |
| `anthropic` | Anthropic's Messages API | `ANTHROPIC_API_KEY` |
| `openai` | OpenAI's Chat Completions, and anything that speaks it: OpenRouter, vLLM, Ollama, gateways | `OPENAI_API_KEY` |

A block sends its provider's usual key unless it sets its own: `bearer_token`,
or an `authorization` or `x-api-key` header.

```toml
[llm.claude-team]
provider = "anthropic"
http_headers = { "x-api-key" = { env = "TEAM_CLAUDE_KEY" } }
```

A block whose key is not set stays defined. A session that uses it fails with
why, such as `the llm gpt needs OPENAI_API_KEY set`.

## Settings

| Key | What it is |
| --- | --- |
| `provider` | `anthropic` or `openai`. |
| `base_url` | The API's base, such as `http://gpu-box:8000/v1`. The provider's own unless given. |
| `bearer_token` | A secret, sent as `Authorization: Bearer`. |
| `http_headers` | Headers for every call. Each value is text or a secret. |
| `retries` | How many more times a call is tried when the provider is busy, unreachable or cuts off. `3` unless given. |
| `max_retry_wait` | The longest it waits between tries, even when asked to wait longer. `60s` unless given. |
| `stream_timeout` | How long a stream may send nothing before the call fails. `300s` unless given. |

## Model profiles

subs knows each model's context window, most output, inputs and price, from
[models.dev](https://models.dev). It has a copy built in, and refreshes it
once a day as it is used, unless `refresh_models = false`. A new session starts
with what is known then, and keeps it. It knows the models of
`api.anthropic.com`, `api.openai.com` and `openrouter.ai`. A model on any other
URL is known only by what you write:

```toml
[llm.local]
provider = "openai"
base_url = "http://gpu-box:8000/v1"

[llm.local.model."qwen3-coder"]
context = 128000
max_output = 32000
inputs = ["text"]
price = { input = 0, output = 0 }
```

| Field | What it is |
| --- | --- |
| `context`, `max_output` | Tokens in its window, and the most it writes. |
| `inputs` | What it reads: `text`, `image`, `pdf`. |
| `max_image`, `max_pdf` | The largest file of each, in bytes. |
| `cache` | The prompt cache lifetimes it takes, such as `["5m", "1h"]`. |
| `system_messages` | Whether it takes system messages mid-conversation. |
| `price` | Dollars per million tokens: `input`, `output`, `cache_read`, `cache_write`. |

Each field you write is over what models.dev says, a price as a whole. The profile decides the defaults: the
most `max_tokens`, when to [compact](./85-compaction.md), and which files the
model is sent.

## What each call records

Each model call closes with its token counts and cost, in its attributes:

```json
{"input": 1200, "output": 30, "cache_read": 1024, "cache_write": 0, "stop": "tool_use", "cost": 0.0041}
```

`input` counts only tokens neither read from nor written to the cache, so each
token is priced once. `cost` is in dollars: what the provider says it charged, as
OpenRouter does, or else the price when the call ran, if it covers every count.

A failed call closes `error` with `{message, code?}`. `code` is
`context_overflow` when the request was too long for the model, which the
default worker answers by [compacting](./85-compaction.md), and `output_limit`
when the model used all of `max_tokens` before it answered. If it got a reply,
its attributes are there too. See [Retries](./210-retries.md) for answers that
are cut off.

## Caching and rendering

A request is built from the path and its config, and nothing else. The same
path gives the same bytes, on every try and after a restart, so the provider's
prompt cache holds. Appending to a path keeps the earlier request as a prefix.
