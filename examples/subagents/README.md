# subagents

The lead, on Opus, gives research to a `researcher` on Haiku, which has
DeepWiki's tools. The researcher sees only its task. The lead can also leave
`agent` out, and a copy of itself, which knows the conversation, does the task.

```sh
export ANTHROPIC_API_KEY=sk-ant-...
subs serve
node ../chat.mjs
```

Ask it to compare how two repositories do something. The researchers run in
the same session, each on its own branch.
