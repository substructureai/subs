---
title: Config
group: Reference
---

`subs.toml` is the whole deployment: where it serves, its keys, its model
blocks, MCP servers, presets, workers and executors. `subs serve` reads
`subs.toml` in the working directory, or the file given with `--config`.

```toml title="subs.toml"
database = "sessions.db"
port = 4000

[llm.claude]
provider = "anthropic"

[agent.default]
llm = "claude"
model = "claude-sonnet-5-5"
```

An unknown key, a preset that names something the file does not define, or a
URL that is not HTTP refuses the file, and subs does not start.

## Values

- **Secrets** are `{ env = "NAME" }` or `{ file = "PATH" }`, a file beside
  `subs.toml` unless the path is absolute, read whole when subs starts, with
  whitespace around it dropped. A string is never a secret, and there is no
  `${VAR}`.
- **Sizes** are `"200KB"` or `"32MB"`, a KB being 1,024 bytes.
- **Durations** are `"30s"` or `"10m"`.
- **Headers**, `http_headers`, are a table of names to text or secrets. With a
  `bearer_token`, `authorization` can't be set here too.

## Server

| Key | Default | What it is |
| --- | --- | --- |
| `database` | required | The SQLite file, relative to the working directory. Sessions' files are in another beside it, `NAME.files.db`. |
| `host` | `"127.0.0.1"` | Where it listens. `"0.0.0.0"` for every interface. |
| `port` | required | The port. |
| `api_key` | none | A secret every request must send as `Authorization: Bearer`. See [Authentication](./190-auth.md). |
| `public_url` | none | Where browsers reach subs, for [sign-ins](./45-sign-ins.md). |
| `token_key` | none | 32 bytes in base64, a secret: seals sign-in tokens and signs links. Given with `public_url`. |
| `return_to` | none | Where people land after a sign-in. |
| `max_blob` | `"32MB"` | The largest file, and the largest reply from a worker or executor. |
| `max_text_part` | `"16KB"` | Text larger than this in a tool result is stored as a blob, not in the log. |

## `[llm.NAME]`

| Key | Default | What it is |
| --- | --- | --- |
| `provider` | required | `anthropic` or `openai`. |
| `base_url` | the provider's | The API's base URL. |
| `bearer_token` | the provider's key variable | A secret sent as `Authorization: Bearer`. |
| `http_headers` | none | Headers for every call. |
| `retries` | `3` | More tries for a busy, unreachable or cut-off provider. |
| `max_retry_wait` | `"60s"` | The longest wait between tries. |
| `stream_timeout` | `"300s"` | How long a stream may be silent. |

`[llm.NAME.model."ID"]` gives one model's profile on the block: `context`,
`max_output`, `inputs`, `max_image`, `max_pdf`, `cache`, `system_messages` and
`price`. See [LLMs](./70-llms.md).

## `[mcp.NAME]`

| Key | Default | What it is |
| --- | --- | --- |
| `url` | required | The server's streamable HTTP endpoint. |
| `bearer_token` | none | The deployment's key for it. |
| `http_headers` | none | Headers for every request. |
| `timeout` | `"10s"` | For connecting and listing tools. |
| `description` | the server's instructions | What the model is told it is for. |
| `oauth` | none | `{ client_id, client_secret? }`: the app subs signs in as. |

See [MCP servers](./40-mcp.md) and [Sign-ins](./45-sign-ins.md).

## `[volume.NAME]`

Files from outside, which agents use as volume `NAME`. See
[Volumes](./90-files.md#volumes-from-outside).

| Key | Default | What it is |
| --- | --- | --- |
| `url` | required | Where to get its files: a gzipped tarball's URL, with `{ref}` where a branch, tag or commit goes. |
| `description` | none | What the model is told it has. |
| `bearer_token` | none | Sent as `Authorization: Bearer`. |
| `http_headers` | none | Headers for every request. |

## `[toolset.NAME]`

Tools and volumes under one name, for agents and MCP clients. See
[Toolsets](./95-toolsets.md).

| Key | Default | What it is |
| --- | --- | --- |
| `description` | none | What an MCP client is told of it first. |
| `mcp` | `[]` | MCP servers whose tools it has. |
| `volumes` | `[]` | Volumes from outside it can read. |
| `sessions` | `[]` | Owners whose sessions it can read, given a session's id. |
| `allow_destructive` | `false` | It has the servers' destructive tools too. |

## `[login]`

Who logs in to toolsets, and how. See [Logging in](./195-login.md).

| Key | Default | What it is |
| --- | --- | --- |
| `issuer` | required | The OpenID provider that says who a person is. |
| `client_id`, `client_secret` | required | The app subs is to it. The secret is `{ env }` or `{ file }`. |
| `allow` | required | The emails of those who may log in. |
| `redirect_uris` | `[]` | Where clients on the web take their answer. |

## `[agent.NAME]`

A preset: config defaults, read when a request names it.

| Key | Default | What it is |
| --- | --- | --- |
| `llm`, `model` | | The block and model. Both or neither. |
| `system` | none | The system text. |
| `system_file` | none | A file beside `subs.toml` holding the system text, or a list of files, joined in order. Not with `system`. |
| `effort` | none | Reasoning effort, sent to the provider as written. |
| `max_tokens` | the model's most | The most it writes in one answer. |
| `cache_ttl` | the provider's | The prompt cache's lifetime: `"5m"`, `"1h"`. |
| `mcp` | `[]` | MCP servers whose tools it has. |
| `volumes` | `[]` | Volumes from outside it can use. |
| `toolsets` | `[]` | [Toolsets](./95-toolsets.md) it has besides `mcp` and `volumes`. |
| `defer` | `false` | Send no MCP tools; offer [tool search](./65-deferred-tools.md). |
| `codemode` | `false` | `true`, or its limits: the model gets one tool, `run_code`. See [Code mode](./67-code-mode.md). |
| `subagents` | `[]` | `{ name, description, agent?, config? }`. See [Subagents](./80-subagents.md). |
| `worker` | `"default"` | The worker that decides. |
| `max_attachment_in_context` | a tenth of the context | The largest text file of a user's sent whole, in bytes. |
| `max_result_in_context` | a tenth of the context | The largest tool result sent whole, and the most one `file_read` reads, in bytes. |
| `attachments_dir` | `"attachments"` | Where a user's files are saved in the session's volume. |
| `results_dir` | `"results"` | Where a tool's files and long results are saved. |
| `send_files` | `false` | The model can send a file to the person, with `file_send`. See [Files](./90-files.md#sending-a-file). |
| `max_depth` | `2` | How deep subagents nest. |
| `max_model_calls` | none | The most times one request asks the model. The last can call no tool, and the model is told to answer with what it has. |
| `compact_at` | `0.8` | The share of the context that starts [compaction](./85-compaction.md). `0` never. |
| `compaction` | none | A config patch for the summary, such as a cheaper model. |

## `[worker.NAME]`

A [remote worker](./50-workers.md). `default` is built in and can't be defined.

| Key | Default | What it is |
| --- | --- | --- |
| `url` | required | Where decisions are POSTed. |
| `bearer_token` | none | Sent as `Authorization: Bearer`. |
| `http_headers` | none | Headers for every decision. |
| `timeout` | `"60s"` | For one decision, retries included. |

## `[executor.KIND]`

A [remote executor](./60-tools.md) for tool calls of kind `KIND`. The built-in
kinds, `model`, `mcp`, `decide`, `timer` and `branch`, can't be defined.

| Key | Default | What it is |
| --- | --- | --- |
| `url` | required | Where calls are POSTed. |
| `bearer_token` | none | Sent as `Authorization: Bearer`. |
| `http_headers` | none | Headers for every call. |
| `timeout` | `"10m"` | For one call, retries included. |

A worker's or executor's secret that is not set stops subs from starting. A
model block's or MCP server's stays defined, and a session that uses it fails
with why.

## Logs

`RUST_LOG` sets what is logged to stderr, `info,rmcp=warn` unless set, such as
`RUST_LOG=subs=debug,info`.
