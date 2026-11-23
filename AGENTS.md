### Rust crates
```
crates/session           → One session: rules, state, log, stores
crates/host              → Runs sessions: server, providers, connectors, transports
crates/subs              → The `subs` CLI
```

### TypeScript packages
```
@substructure.ai/cli     → npm wrapper shipping the Rust CLI binary
```

### Session model
1. Everything is an event in one append-only log.
2. The log is read as a tree, where every result sits below its request.
3. A branch is a line of work, and branches grow and split freely: the conversation, a subagent, an edit.
4. A model sees only its branch, so its prompt is predictable and the cache holds.
5. A worker outside the engine reads a branch and decides what happens next, and its decision goes back into the log.

### Layers
Each layer is a way of reading the one below it. Only the bottom one is ever written.

1. **Log.** Everything that happened, in order: every message, request, result and decision, and every dispatch, attempt and retry. Events are only added to the end, never edited or deleted. It is the only thing stored.
2. **Tree.** The log arranged by what came after what. Every message, config change, state change, request and result is a node with a parent. A result sits below its request: on the branch's path while the branch is there, directly under the request once it has moved on. Nothing writes to the tree except the log.
3. **Branches.** A branch is a name pointing at one node. Main is the conversation the user sees; a subagent, an edit and an old version each get their own. Moving a branch is an event. A turn is a request on main: a user's message opens it, and the end of the reply answers it.
4. **Path.** Walk up from a node to the root. What you pass is everything that point knows: messages, config, state, tools, connections. Nothing off the path counts.
5. **Prompt.** The path turned into the bytes sent to the model. The same path always gives the same bytes, so the cache keeps hitting.
6. **Work.** A request on a branch with no result under it yet: waiting on the model, a tool, a person, a subagent or a connection. The engine runs it. If the branch moves off it, it is cancelled.
7. **Decisions.** A worker gets a path and its open work and says what happens next. Without a worker, the engine decides the same way. A trigger waits in delivery until its branch is free; the decision is asked when it is sent, at the branch's pointer then, and the worker's reply is its result.
8. **Delivery.** How each piece of work is going: attempts, deadlines, retries, wake times and read cursors. Read from the delivery events in the log. Nothing that decides or displays reads it; an executor only hands back the attempt number it was given.

Clients sit beside the stack: they read main's events, are told on main when the run waits on them, and send commands.

Rules:
- A layer reads only the layer below it. Nothing reads session-wide state on the side.
- Snapshots and indexes are shortcuts for rebuilding from the log, never a second source.
- A summary stored beside an event is a cache: replay must reproduce it, and the engine never reads it back.
- Changes go in at the bottom. A decision becomes events; the tree grows from them.
- Delivery is in the log like everything else, but it never changes what a point knows or what the model sees, and nothing that decides or displays reads it.

### Coding guidelines:
Keep comments to an absolute minimum and use as few words as possible.

### CHANGELOG.md:
Keep CHANGELOG.md current. Write one short sentence for each item. Write what changed, not why or how. The reader skims the list; details live in the code and the commits. Compare each item to the last release, not to the last commit. If a change only modifies something added after the last release, do not write an item. If related changes tell one story, write one item. Write items only for changes to the code. Do not write items for changes to the documents or to the examples. Write all items in ASD-STE100. Example items: "Failed decisions now retry or end the run with the error." "Add a Slack adapter."

