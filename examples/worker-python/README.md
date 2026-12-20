# worker-python

A worker of your own, in Python's standard library. It serves two routes:

- `POST /worker`: subs asks it what each branch does next. It takes the
  default worker's proposal and changes two things. Each config gets a tool of
  its own, `get_time`. Each tool call becomes an `interrupt` that waits for a
  person, and runs only if they approve.
- `POST /get_time`: the executor that runs `get_time`.

```sh
export WORKER_TOKEN=$(openssl rand -hex 16)
python3 server.py
```

In another terminal:

```sh
export WORKER_TOKEN=...            # the same
export ANTHROPIC_API_KEY=sk-ant-...
subs serve
```

Then chat. `chat.mjs` asks you about each tool call:

```sh
node ../chat.mjs
> What time is it in Tokyo?
Run get_time with {"timezone":"Asia/Tokyo"}? [y/N] y
It is 11:25 PM on Sunday in Tokyo.
```

The worker keeps the calls it asked about in its branch's `state`, which subs
stores and sends back with the next decision. So it keeps nothing itself.
