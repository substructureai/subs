---
title: Logging in
group: Running it
---

People can use [toolsets](./95-toolsets.md) from their own Claude, or any other
MCP client, with no key. They add the toolset's address, and log in with an
account they have, such as Google.

```toml title="subs.toml"
public_url = "https://agents.example.com"
api_key = { env = "SUBS_API_KEY" }
token_key = { file = "token.key" }

[login]
issuer = "https://accounts.google.com"
client_id = "1234.apps.googleusercontent.com"
client_secret = { env = "GOOGLE_CLIENT_SECRET" }
allow = ["ana@example.com", "bo@example.com"]
redirect_uris = ["https://claude.ai/api/mcp/auth_callback"]
```

| Key | Default | What it is |
| --- | --- | --- |
| `issuer` | required | The OpenID provider that says who a person is, such as `https://accounts.google.com` or `https://slack.com`. |
| `client_id`, `client_secret` | required | The app subs is to the provider. |
| `allow` | required | The emails of those who may log in. |
| `redirect_uris` | `[]` | Where clients on the web take their answer. A client on the person's own machine, such as Claude Code, needs none. |

`public_url` is HTTPS, but for a trial on `localhost`, and has no path.

## Setting up Google

In the [Google Cloud console](https://console.cloud.google.com/auth/clients), make
an OAuth client of type **Web application**, with
`https://agents.example.com/login/callback` as its redirect URI. subs asks only for
the person's email.

## Adding a toolset to Claude

- **Claude on the web, desktop or phone**: add a custom connector with the URL
  `https://agents.example.com/toolsets/support/mcp`.
- **Claude Code**: run this, then `/mcp` to log in.

```sh
claude mcp add --transport http support https://agents.example.com/toolsets/support/mcp
```

The person logs in with the provider. Then subs shows them a page to connect their
own account on each of the toolset's servers that takes a
[sign-in](./45-sign-ins.md), and to let the client in.

## What a person can do

A person is the [owner](./190-auth.md) whose id is their email, in lower case. They
have their own sign-ins and their own log, `toolset:local:NAME:EMAIL`.

- Everyone in `allow` can use every toolset.
- Their login reaches only the toolset it was made for, and no other route.
- A server or volume with a key in the config is used with that key, whoever asks.

To let someone in or out, change `allow` and restart subs. Someone taken out is out
at once.

## How it works

subs is an OAuth 2.1 authorization server, as MCP requires, for its own toolsets.

- Clients register themselves (RFC 7591), and only with a redirect URI that is in
  `redirect_uris` or on the person's own machine.
- An access token lasts an hour. A refresh token works once, and gives the next.
  One that is used again a minute later ends the login. A login unused for 30 days
  ends.
- Tokens are signed with a key made from `token_key`. With another `token_key`,
  everyone logs in again.
