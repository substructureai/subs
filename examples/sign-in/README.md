# sign-in

Sentry and Linear use OAuth, so each owner signs in with their own account.
subs finds this out from the servers. The config only gives their URLs.

```sh
openssl rand -base64 32 > token.key
export ANTHROPIC_API_KEY=sk-ant-...
subs serve
```

Sign owner `me` in to Sentry from a terminal. It opens a browser:

```sh
subs connect sentry --owner me
```

An app does the same over HTTP: it reads the owner's connections, each with a
`connect` link to show the person.

```sh
curl 'localhost:4000/connections?owner=me'
```

Then chat as `me`. The agent has Sentry's tools, and no Linear tools until
`me` signs in to Linear:

```sh
SUBS_OWNER=me node ../chat.mjs
```

Sign out with `curl -X DELETE 'localhost:4000/connections/sentry?owner=me'`.
