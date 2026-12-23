---
title: Compaction
group: Building agents
---

A long conversation fills the model's context. The default worker then starts
the branch again from a summary.

```toml title="subs.toml"
[agent.default]
llm = "claude"
model = "claude-sonnet-5-5"
compact_at = 0.8
compaction = { llm = "claude", model = "claude-haiku-5-5" }
```

## When

Before it asks the model, the worker checks the last answer's token count. Over
`compact_at` of the model's context, 0.8 unless set, it compacts. `0` never
does. A model whose context is not known is never compacted this way.

When a call fails because the request was too long, it compacts to the last
request that fit, and asks again.

## How

1. It forks a branch where it compacts, and asks it for a summary of the
   conversation, with the config's `compaction`: a patch, such as a cheaper
   model. With no `compaction`, the summary uses the same model and shares the
   prompt cache.
2. It resets the branch to a new root: the config, then the user's latest
   messages, then the summary as a user message. The messages are kept word for
   word, without their files, up to 20,000 tokens at about 4 bytes each, or a
   tenth of the model's context if that is less.
3. The session's [files](./90-files.md) are kept. The summary gives the path and
   ref of each file the work needs, so the model can still read them.
4. It asks the model again.

The old messages stay in the session's history, off the branch's path. The
summary is a branch of its own, and its cost is recorded like any model call's.

A summary that fails fails the turn with why, and the branch stays as it was.
Stopping the turn during a summary cancels it, and the branch stays as it was.

## Loops

A path that is already over `compact_at` right after a summary is not
summarised again until it grows by a quarter of the context. A request that is
too long with fewer than two answers since the root fails with why, as
compacting could not help.

## Known limits

After a request that was too long, the steps after the last request that fit
are not in the summary.
