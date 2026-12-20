---
title: Subagents
group: Building agents
---

A subagent is another agent the model hands a task to. It runs on its own
branch of the same session.

```toml title="subs.toml"
[agent.lead]
llm = "claude"
model = "claude-opus-5-5"
subagents = [
  { name = "researcher", description = "Finds and reads sources.", agent = "researcher" },
]

[agent.researcher]
llm = "claude"
model = "claude-haiku-5-5"
system = "You research. Be thorough."
mcp = ["deepwiki"]
```

The model gets one tool, `subagent`:

```json
{"agent": "researcher", "task": "How does tokio's scheduler steal work?", "background": false}
```

- A listed subagent starts empty, with only its task, and its own config: a
  preset, `agent`, and a patch over it, `config`.
- With no `agent`, a **copy** of the caller does the task. It sees the whole
  conversation and has the caller's config, so it shares the prompt cache.
- Several subagent calls in one answer run at once.

## Blocking and background

By default the caller waits. The subagent's answer is the tool result.

With `"background": true`, the tool result is at once `researcher is working as
HANDLE`. The caller goes on. When the subagent answers, its answer is appended
as a user message, `HANDLE answered: …`, at the next point where nothing else is
running, and the model is asked again. The caller's turn ends only after every
background subagent has answered.

## Depth

A request from outside has depth 0, and a subagent's is its caller's plus 1.
The `subagent` tool is offered only below `max_depth`, 2 unless set.

## Cancelling

Stopping the caller's turn cancels every subagent it started, blocking or in
the background, and everything they run.

## Reading them

Each subagent is a branch with a random name. Its request is a `branch` call
whose `maker` is the caller's branch. Clients that show only `main` show only
the conversation. A trace view shows the whole tree. See [Events](./240-events.md).

A subagent's branch stays after it answers. It is never reused.
