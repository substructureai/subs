# basic

One agent, `default`, on Claude.

```sh
export ANTHROPIC_API_KEY=sk-ant-...
subs serve
```

In another terminal:

```sh
node ../chat.mjs
```

Or with curl. Start a session for owner `me`, with a message:

```sh
curl localhost:4000/sessions/s1 -H 'content-type: application/json' -d '{
  "type": "send", "id": "turn-1", "kind": "branch", "branch": "main",
  "owner": "me", "body": {"agent": "default", "content": "Hello!"}
}'
```

Then read what happened. The turn's `call.closed` event holds the answer:

```sh
curl -N 'localhost:4000/sessions/s1/events?since=0' -H 'accept: text/event-stream'
```
