---
title: Code mode
group: Building agents
---

In code mode the model has one tool, `run_code`. It writes JavaScript that
calls the other tools. A script can chain calls, run them at once, and pick out
what it needs from a large result, so the model reads less.

```toml title="subs.toml"
[agent.default]
llm = "claude"
model = "claude-sonnet-5-5"
mcp = ["github"]
codemode = true
```

## What the model sees

`run_code` takes `{code}`. Its description says how to write a script, and
declares the tools in TypeScript:

```ts
declare const tools: {
  // Finds tools by words in their names, servers and descriptions, or by exact names.
  tool_search(input: { query: string }): Promise<string>;
  // The time now in a time zone.
  get_time(input: { timezone: string; }): Promise<unknown>;
  github: {
    // Get an issue
    get_issue(input: { owner: string; repo: string; number: number; }): Promise<unknown>;
  };
};
```

- A tool is `tools.NAME`. An MCP tool is `tools.SERVER.NAME`.
- A name that is not an identifier is in brackets: `tools["my-server"]["create-issue"]`.
- Declarations take at most a tenth of the model's context, or 12 KiB if its context
  is not known. The tools that do not fit are named, not declared.
- With `defer`, MCP tools are not declared. The script finds them.

## A script

`code` is the body of an async function:

```js
const issues = await Promise.all([1, 2, 3].map((number) =>
  tools.github.get_issue({ owner: "acme", repo: "app", number })));
console.log(issues.length, "issues");
return issues.map((issue) => issue.title);
```

- A call returns the tool's result. Text that is JSON is parsed.
- A call that fails throws an `Error` with the tool's message. A script can
  catch it.
- A file in a result, such as an image, is an object. The result is that file, or
  a list of its text and files. The model sees the files the script returns.

The model reads what the script printed and returned:

```
Script finished.
Printed:
3 issues
Returned:
["Login fails","Slow search","Typo on home page"]
```

A script that throws:

```
Script failed.
Error: no such issue
    at <program>:2:7
Printed:
3 issues
```

## Finding tools

`tools.tool_search({query})` answers with declarations, as text. It finds the
5 tools with the most of the query's words in their name, their server's name
or their description. A query of exact names, such as
`"github.get_issue, get_time"`, gives just those. The server's name may be
left out. The model prints the answer, and calls the tools in its next script.

A search is one of the script's calls, and counts toward `max_tool_calls`. subs
answers it at once, without waiting for a decision, and puts it on the log as a
call that opened and closed together. A later run is given that answer.

## How a script runs

Each of a script's calls is a real call on the log. Its executor sees an
ordinary tool call.

A script runs again from the start each time one of its calls closes. It is
given the results it has, and runs until it waits for one it has not. So:

- It survives a restart. Nothing but the log is kept.
- It must make the same calls each time. `Date` is fixed for the whole script,
  and `Math.random` gives the same numbers. A script that makes a different
  call on a later run fails.
- Work before a call is done again on each run. Calls and their results are
  not.

Stopping the turn cancels the script's open calls.

## What a script can call

- MCP tools, a client's tools, your own kinds, and the file tools. A file
  tool's call is answered at once, so it never makes the script run again.
- Subagents, which block until they answer. Not in the background.
- Not `call_tool`. Use the tool's name.

A tool the model calls directly is refused, and told how to call it from
`run_code`.

## Limits

`codemode = true` uses the defaults. A table sets them:

```toml
codemode = { timeout = "5s", max_tool_calls = 50 }
```

| Key | Default | What it is |
| --- | --- | --- |
| `timeout` | `"10s"` | The most compute one run takes. Waiting for calls is not counted. |
| `max_heap` | `"64MB"` | The most memory it holds. |
| `max_output` | `"64KB"` | The most it prints and returns. Past it, the rest is cut. |
| `max_tool_calls` | `1000` | The most calls it makes. |

A script that passes a limit fails, saying which.

## Sandbox

Scripts run in [PsychoScript](https://crates.io/crates/psychoscript), inside
subs. There is no network, timer or module. A script reaches the session's
[files](./90-files.md) only through the file tools. Nothing else is kept
between scripts.

## Workers

The default worker runs scripts. A worker of your own changes its proposal as
usual. A script's call is a call in that proposal, so a worker can [ask a
person](./100-interrupts.md) first. Until it is made, the call is proposed
again on each decision.
