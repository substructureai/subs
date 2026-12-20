---
title: Workers
group: Building agents
---

A worker decides what a branch does next. The built-in worker, `default`, runs
an agent. A worker of your own is an HTTP endpoint, in any language, that
changes what the default would do, or replaces it.

```toml title="subs.toml"
[worker.ask]
url = "https://my-app.example.com/worker"
bearer_token = { env = "WORKER_TOKEN" }

[agent.default]
llm = "claude"
model = "claude-sonnet-5-5"
worker = "ask"
```

A session started with this preset has `main` decided by `ask`.

## A decision

Each time something happens on a branch, subs POSTs a decision to the worker:

```json
{
  "session": "s1",
  "owner": {"tenant": "local", "id": "u1", "connections": {…}},
  "decision": {"branch": "main", "current": "turn-1", "since": 48, "until": 51},
  "branch": {"tip": "n9", "worker": "ask", "state": {…}},
  "current_since": 31,
  "events": […],
  "proposal": […]
}
```

| Field | What it is |
| --- | --- |
| `decision.current` | The request the branch is working on. |
| `events` | What happened on the branch since its last decision: the log from `since` to `until`. |
| `proposal` | The actions the default worker would take. `null` if it can't decide, with `proposal_error` saying why. |
| `branch.state` | What this worker kept from its last decision. |
| `current_since` | Where the current request started in the log. |
| `owner.connections` | The owner's [sign-ins](./45-sign-ins.md). |

The worker answers with the actions to take, and the state to keep:

```json
{"actions": […], "state": {…}}
```

`actions` is the whole list. To do what the default would, send back
`proposal`. `state` replaces the branch's. Leave it out to keep it.

## Actions

| Action | What it does |
| --- | --- |
| `{"type": "append", "id", "body"}` | Adds a node at the branch's tip: a message, or a config. |
| `{"type": "call", "id", "kind", "branch", "from", "body"}` | Makes a call, and waits for it: the model, a tool, a subagent. |
| `{"type": "send", …}` | Makes a call that runs on its own. Its close is not heard. |
| `{"type": "close", "call", "outcome", "body"}` | Closes a call. Closing the current request finishes it. |
| `{"type": "fork", "branch", "tip", "worker"}` | Starts a branch at a node. |
| `{"type": "reset", "branch", "tip"}` | Points a branch at another node. |

Ids are yours to choose, and opaque. A call can be made `from` a node appended
earlier in the same list. See [Protocol](./230-protocol.md) for every shape.

## Building on the proposal

Most workers keep the proposal and change a part of it. The
[worker examples](https://github.com/substructureai/substructure/tree/main/examples/worker-node)
do two things:

- add a tool of their own to each config in the proposal;
- turn each tool call into an [interrupt](./100-interrupts.md) that waits for a
  person, and make the real call once they approve.

```js
for (const action of proposal) {
  if (action.type === "append" && action.body.config && "tools" in action.body.config) {
    action.body.config.tools = [...(action.body.config.tools ?? []), getTime];
  }
}
return { actions: proposal };
```

A tool a worker adds to a config runs on the executor for its kind. See
[Tools](./60-tools.md).

## Rules

- **Decide from `events`.** `branch.tip` and `branch.state` are safe to read. A
  call's close may land after `until`. You hear of it in a later decision.
- **One decision at a time.** A branch's next decision waits for this one.
- **Stateless or not.** A worker can keep its own copy of a path, read the
  path with `GET /sessions/{s}/nodes?node={tip}`, or keep what it needs in
  `state`.
- **Failures.** A non-2xx status, a timeout or an unreadable reply fails the
  decision, and with it the request. Connection errors and 5xx are tried again
  3 times, after 0.2, 0.4 and 0.8 s. `timeout`, `60s` unless set, bounds it all.
- **Replies** are at most `max_blob`. Redirects are not followed.
- **Auth.** subs sends `bearer_token` and `http_headers`. Check them. A worker's
  key that is not set stops subs from starting.
