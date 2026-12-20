# deferred-tools

Four MCP servers, with `defer = true`. The model is sent none of their tools.
It gets `tool_search`, to find them, and `call_tool`, to run them. The request
stays small and the prompt cache holds, however many tools there are.

```sh
openssl rand -base64 32 > token.key
export ANTHROPIC_API_KEY=sk-ant-...
subs serve
subs connect sentry --owner me     # and linear, notion: optional
SUBS_OWNER=me node ../chat.mjs
```
