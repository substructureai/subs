# client-tool

[`client.mjs`](./client.mjs) offers the agent a tool, `local_time`, that the
client runs itself. When the model calls it, the call waits until the client
closes it with the result.

```sh
export ANTHROPIC_API_KEY=sk-ant-...
subs serve
node client.mjs "What time is it here?"
```
