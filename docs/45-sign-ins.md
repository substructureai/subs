---
title: Sign-ins
group: Building agents
---

Many MCP servers, such as Sentry, Linear, Notion and GitHub, act as a person.
Each owner signs in with their own account, and only that owner's sessions use
it.

## Setup

```toml title="subs.toml"
public_url = "https://agents.example.com"
token_key = { file = "token.key" }
return_to = "https://app.example.com/settings/connections"   # optional

[mcp.sentry]
url = "https://mcp.sentry.dev/mcp"
```

```sh
openssl rand -base64 32 > token.key
```

- `public_url` is where browsers reach subs. The sign-in server sends people
  back to `public_url/oauth/callback`.
- `token_key` seals the tokens and signs the links. Keep it with the database:
  without it, no sign-in can be read.
- `return_to` is where people land after signing in. Without it, subs shows a
  page that says how it went.

The config does not say which servers use OAuth. subs reads it from each
server's [Protected Resource Metadata](https://datatracker.ietf.org/doc/html/rfc9728).

## Signing in

From a terminal, with the config subs runs and its API key set:

```sh
subs connect sentry --owner u1
```

It asks the subs at `public_url` for the link, opens the browser, and says who
signed in, or why the sign-in failed.

From an app, read the owner's connections. Each server that takes a sign-in has
a `connect` link, new each time:

```sh
curl https://agents.example.com/connections?owner=u1 -H "authorization: Bearer $SUBS_API_KEY"
```

```json
{
  "sentry": {
    "url": "https://mcp.sentry.dev/mcp", "auth": "oauth",
    "card": {"title": "Sentry", "icons": ["…"]},
    "connect": "https://agents.example.com/connect/sentry?t=…",
    "connected_at": 1797771698000, "expires_at": 1797775298000,
    "refreshable": true, "scopes": ["org:read", "project:read"],
    "account": {"id": "12345", "name": "Ana", "email": "ana@example.com"}
  },
  "jira": {"url": "https://jira.example.com/mcp", "auth": "config"}
}
```

Show the link only to the person who owns `u1`. Whoever opens it connects their
own account to `u1`. The link lasts 24 hours.

Sign out with `DELETE /connections/sentry?owner=u1`. subs forgets the tokens,
and revokes them with the sign-in server if it can.

## What the agent sees

A session has the tools of each server whose sign-in works, and no others. The
model is never shown a link, and is not told a server is missing. The request
after a sign-in adds the server's tools, and the request after a sign-out takes
them away.

## When a sign-in stops working

subs refreshes a token before it expires. A sign-in that can't be used again
keeps an `error` until the owner signs in again:

| Error | Why |
| --- | --- |
| `expired` | It expired, and there was no refresh token. |
| `refresh_rejected` | The sign-in server refused the refresh. |
| `client_expired` | The app subs registered as has expired. |
| `token_rejected` | The server refused the token, even after a refresh. |
| `issuer_changed` | The server now names another sign-in server. |

A refresh that fails for another reason, such as a timeout, is tried again next
time.

An attempt to sign in that fails, such as when the person says no, is kept as
`failed_sign_in`, until a sign-in succeeds. A sign-in that already works is
kept as it is.

```json
"failed_sign_in": {"error": "access_denied", "at": 1797771698000}
```

When a server says a tool needs more scopes, they join `scopes_wanted`, and the
next sign-in asks for them.

## How subs signs in

It is OAuth 2.1 with PKCE, as MCP requires. subs signs in as:

1. the app in the server's `oauth` setting, if given;
2. else its own [Client ID Metadata Document](https://datatracker.ietf.org/doc/draft-ietf-oauth-client-id-metadata-document/),
   at `public_url/oauth/client.json`, if the sign-in server takes one and
   `public_url` is HTTPS;
3. else an app it registers ([RFC 7591](https://datatracker.ietf.org/doc/html/rfc7591)),
   one for each owner and server, kept for that owner's next sign-in.

```toml
[mcp.github]
url = "https://api.githubcopilot.com/mcp/"
oauth = { client_id = "Iv1.abc", client_secret = { env = "GITHUB_SECRET" } }
```

## Security

- Tokens are sealed in the database, each bound to its tenant, owner and
  server. A row moved to another owner does not open.
- A token is never logged, never returned by an API, and sent only to its
  server, which may not redirect it.
- The sign-in routes, `/connect`, `/oauth/callback` and `/oauth/client.json`,
  take no API key. `/connections` does.
