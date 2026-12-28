---
title: Self-hosting
group: Running it
---

subs is one binary and two SQLite files. Run it anywhere you can run a
container or a Linux process, and you hold every key.

## What it needs

- One process. Sessions are in a SQLite file, so run one copy, not several.
- A disk that keeps the database, the files database beside it, and `token.key` if owners sign in.
- HTTPS in front, from a proxy or your platform. subs serves plain HTTP.
- The keys of your model providers, in its environment.

## A config for production

```toml title="subs.toml"
database = "/data/sessions.db"
host = "0.0.0.0"
port = 8080
api_key = { env = "SUBS_API_KEY" }

public_url = "https://agents.example.com"
token_key = { file = "token.key" }

[llm.claude]
provider = "anthropic"

[agent.default]
llm = "claude"
model = "claude-sonnet-5-5"
```

- `host = "0.0.0.0"` listens beyond this machine. It is `127.0.0.1` unless set.
- `api_key` makes every request carry `Authorization: Bearer KEY`. Without it,
  anyone who reaches the port can use every session. See
  [Authentication](./190-auth.md).
- `public_url` and `token_key` turn on [sign-ins](./45-sign-ins.md).
- `database` is relative to the working directory. Secret files are relative to
  `subs.toml`.

## Docker

Each release publishes an image for `linux/amd64` and `linux/arm64`:

```sh
docker run -d --name subs \
  -p 8080:8080 \
  -v subs-data:/data \
  -v $PWD/subs.toml:/etc/subs/subs.toml:ro \
  -v $PWD/token.key:/etc/subs/token.key:ro \
  -e ANTHROPIC_API_KEY -e SUBS_API_KEY \
  ghcr.io/substructureai/substructure:latest
```

The image runs `subs serve --config /etc/subs/subs.toml`, as a user that is not
root, with `/data` as its volume. Build it from source with
`docker build -t subs .` in the repository.

The [docker example](https://github.com/substructureai/substructure/tree/main/examples/docker)
runs it behind Caddy, which gets the TLS certificate.

## A Linux service

```sh
curl -fsSL https://subs.dev/cli.sh | bash
```

```ini title="/etc/systemd/system/subs.service"
[Unit]
Description=subs
After=network-online.target

[Service]
ExecStart=/usr/local/bin/subs serve --config /etc/subs/subs.toml
WorkingDirectory=/var/lib/subs
EnvironmentFile=/etc/subs/env
User=subs
Restart=always

[Install]
WantedBy=multi-user.target
```

## Health and stopping

- `GET /health` answers `200 ok` with no API key. Point your load balancer or
  orchestrator at it.
- On `SIGTERM` or Ctrl-C, subs stops taking requests, lets those in flight
  finish for up to 5 seconds, and exits. Calls still running, such as a model
  call, run again when it starts. See [Durability](./200-durability.md).
- Logs go to stderr. `RUST_LOG` sets the level, `info,rmcp=warn` unless set.

## Proxies

The event stream is server-sent events. subs sends a comment every 15 seconds
while it is quiet, so proxies keep it open. Turn off response buffering for
`/sessions/*/events` if your proxy buffers. Caddy and most platforms need
nothing.

## Backups

Back up the database, the files database beside it, `sessions.files.db` for
`sessions.db`, and `token.key` together. Without the key, sign-ins can't
be read, and owners must sign in again.

Copy live databases with SQLite's backup, not `cp`:

```sh
sqlite3 /data/sessions.files.db ".backup /backups/sessions-$(date +%F).files.db"
sqlite3 /data/sessions.db ".backup /backups/sessions-$(date +%F).db"
```

Or stream them continuously with [Litestream](https://litestream.io).

## Upgrading

Stop subs, replace the binary or image, and start it. The database's schema is
versioned, and a newer subs updates it on start. Back it up first.
