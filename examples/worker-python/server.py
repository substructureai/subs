"""A worker that gives the agent a tool of its own, get_time, runs it, and
asks a person before each tool call. Standard library only."""

import json
import os
from datetime import datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from zoneinfo import ZoneInfo

TOKEN = os.environ.get("WORKER_TOKEN")
PORT = int(os.environ.get("PORT", "3000"))

GET_TIME = {
    "name": "get_time",
    "description": "The time now in a time zone.",
    "input_schema": {
        "type": "object",
        "properties": {
            "timezone": {"type": "string", "description": "An IANA time zone, such as Europe/Paris."}
        },
        "required": ["timezone"],
    },
    "kind": "get_time",
}

# Calls the person is not asked about: questions, and those to the built-in
# file tools. A background subagent answers no tool call, so it is not asked
# about either.
def unasked(action):
    return action["kind"] == "interrupt" or action["body"].get("server") == "files"


def decide(asked):
    """Keeps the default worker's proposal, with get_time in each config's
    tools, and each tool call asked about first, as an interrupt."""
    proposal = asked.get("proposal")
    if proposal is None:
        failed = {"message": asked.get("proposal_error") or "no proposal"}
        close = {"type": "close", "call": asked["decision"]["current"], "outcome": "error", "body": failed}
        return {"actions": [close]}
    state = asked["branch"].get("state") or {"asking": {}}
    approved = []
    for event in asked["events"]:
        if event.get("type") != "call.closed" or event["call"]["id"] not in state["asking"]:
            continue
        call = state["asking"].pop(event["call"]["id"])
        if event["outcome"] == "ok":
            approved.append(call)
    made = {call["id"] for call in approved}
    actions = []
    for action in proposal:
        body = action.get("body")
        if action["type"] == "append" and isinstance(body, dict) and "tools" in body.get("config", {}):
            tools = [tool for tool in body["config"]["tools"] or [] if tool["name"] != GET_TIME["name"]]
            body["config"]["tools"] = sorted(tools + [GET_TIME], key=lambda tool: tool["name"])
        # In code mode a script's call is proposed until it is made.
        if action.get("id") in made:
            continue
        if action["type"] == "call" and isinstance(body, dict) and body.get("tool_call_id") and not unasked(action):
            # The question is on this branch, even for a subagent's call to its own.
            ask = {**action, "id": f"ask-{action['id']}", "kind": "interrupt", "branch": asked["decision"]["branch"]}
            ask["body"] = {**body, "kind": action["kind"]}
            if action["kind"] == "branch":
                ask["body"]["name"] = "subagent"
                ask["body"]["arguments"] = {"agent": body.get("agent"), "task": body.get("content")}
            state["asking"][ask["id"]] = action
            actions.append(ask)
            continue
        actions.append(action)
    return {"actions": actions + approved, "state": state}


def get_time(asked):
    timezone = asked["body"]["arguments"].get("timezone", "")
    try:
        now = datetime.now(ZoneInfo(timezone))
    except Exception:
        return {"outcome": "error", "body": {"message": f"{timezone} is not a time zone."}}
    return {"outcome": "ok", "body": now.strftime("%A %d %B %Y, %H:%M:%S %Z")}


ROUTES = {"/worker": decide, "/get_time": get_time}


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        route = ROUTES.get(self.path)
        if route is None:
            return self.send_error(404)
        if TOKEN and self.headers.get("authorization") != f"Bearer {TOKEN}":
            return self.send_error(401)
        asked = json.loads(self.rfile.read(int(self.headers["content-length"])))
        reply = json.dumps(route(asked)).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)


if __name__ == "__main__":
    print(f"worker on http://127.0.0.1:{PORT}", flush=True)
    ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
