# docker

subs in a container, behind [Caddy](https://caddyserver.com), which gets a
TLS certificate for your domain. Point the domain at the machine first, and
set `public_url` in `subs.toml` to it.

```sh
openssl rand -base64 32 > token.key
export ANTHROPIC_API_KEY=sk-ant-...
export SUBS_API_KEY=$(openssl rand -hex 32)
DOMAIN=agents.example.com docker compose up -d
curl https://agents.example.com/health
```

Sessions are kept in the `data` volume. Back it up, and `token.key` with it:
sign-ins can't be read without the key.
