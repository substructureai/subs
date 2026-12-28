---
title: Authentication
group: Running it
---

subs has one key, `api_key`. Whoever holds it acts for every owner. Your
backend holds it. People and browsers never do.

```toml title="subs.toml"
api_key = { env = "SUBS_API_KEY" }
```

```sh
curl https://agents.example.com/sessions/s1 -H "authorization: Bearer $SUBS_API_KEY"
```

A request without the key, or with another, is a `401` with
`WWW-Authenticate: Bearer`. Without `api_key`, nothing is checked. Leave it out
only when subs listens on `127.0.0.1`.

## Owners

Every session has an owner: whose it is. Your backend names it with the first
action:

```json
{"type": "send", "id": "turn-1", "kind": "branch", "branch": "main", "owner": "u1", "body": {…}}
```

- The owner is set once, and never changes. A first action with no owner is
  refused: `a session starts with an owner`.
- A later action may name the owner. One that names another owner is a `404`.
- The owner is whose [sign-ins](./45-sign-ins.md) the session uses. Pick it so
  that whoever can read the session may use them: a person for a private chat,
  a channel for a channel.

subs only compares owners. What an owner id means is yours: `u1`,
`slack:C123`, `job:nightly`.

## Your users

People can [log in](./195-login.md) to toolsets. For all else, subs does not know
your users. Put your backend in front: it checks who the
person is, picks the owner, and calls subs with the key. A browser that streams
events goes through your backend too, which forwards the stream.

## Session ids

Session ids are chosen by clients and shared by all owners, so make them hard to
guess, such as a UUID. A session another owner holds is a `404`, the same as
one that doesn't exist.

## What takes no key

- `GET /health`.
- With [`[login]`](./195-login.md): `/login/…`, and the documents at
  `/.well-known/oauth-authorization-server` and
  `/.well-known/oauth-protected-resource/toolsets/{toolset}/mcp`.
- The sign-in routes: `/connect/{server}`, `/oauth/callback` and
  `/oauth/client.json`. A connect link is signed by subs, lasts 24 hours, and is
  bound to its owner and server.

## Workers and executors

subs sends a remote worker or executor its `bearer_token` and `http_headers`.
Check them in your endpoint. A worker or executor that calls back into subs,
such as to read a path, uses the API key like any caller.
