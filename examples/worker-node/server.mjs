// A worker that gives the agent a tool of its own, get_time, runs it, and
// asks a person before each tool call. No dependencies.
import { createServer } from "node:http";

const token = process.env.WORKER_TOKEN;
const port = Number(process.env.PORT ?? 3000);

const getTime = {
  name: "get_time",
  description: "The time now in a time zone.",
  input_schema: {
    type: "object",
    properties: { timezone: { type: "string", description: "An IANA time zone, such as Europe/Paris." } },
    required: ["timezone"],
  },
  kind: "get_time",
};

// Tools the person is not asked about: the worker's own file reads and subagents.
const unasked = new Set(["files", "branch", "interrupt"]);

// Keeps the default worker's proposal, with get_time in each config's tools,
// and each tool call asked about first, as an interrupt.
function decide({ decision, branch, events, proposal, proposal_error }) {
  if (!proposal) {
    const failed = { message: proposal_error ?? "no proposal" };
    return { actions: [{ type: "close", call: decision.current, outcome: "error", body: failed }] };
  }
  const state = branch.state ?? { asking: {} };
  const approved = [];
  for (const event of events) {
    const asked = event.type === "call.closed" && state.asking[event.call.id];
    if (!asked) continue;
    delete state.asking[event.call.id];
    if (event.outcome === "ok") approved.push(asked);
  }
  const answered = new Set(approved.map((call) => call.body.tool_call_id));
  const actions = [];
  for (const action of proposal) {
    if (action.type === "append" && action.body.config && "tools" in action.body.config) {
      const tools = (action.body.config.tools ?? []).filter((tool) => tool.name !== getTime.name);
      tools.push(getTime);
      tools.sort((a, b) => a.name.localeCompare(b.name));
      action.body.config.tools = tools;
    }
    // An approval's close is not the tool's result, and the model waits for the tool.
    if (action.type === "append" && answered.has(action.body.tool_call_id)) continue;
    if (action.type === "call" && action.kind === "model" && approved.length) continue;
    if (action.type === "call" && action.body?.tool_call_id && !unasked.has(action.kind)) {
      const ask = { ...action, id: `ask-${action.id}`, kind: "interrupt" };
      ask.body = { ...action.body, kind: action.kind };
      state.asking[ask.id] = action;
      actions.push(ask);
      continue;
    }
    actions.push(action);
  }
  actions.push(...approved);
  return { actions, state };
}

function getTimeIn({ timezone }) {
  try {
    const time = new Date().toLocaleString("en-GB", { timeZone: timezone, dateStyle: "full", timeStyle: "long" });
    return { outcome: "ok", body: time };
  } catch {
    return { outcome: "error", body: { message: `${timezone} is not a time zone.` } };
  }
}

const routes = {
  "/worker": decide,
  "/get_time": ({ body }) => getTimeIn(body.arguments),
};

createServer(async (request, response) => {
  const route = routes[request.url];
  if (request.method !== "POST" || !route) return response.writeHead(404).end();
  if (token && request.headers.authorization !== `Bearer ${token}`) return response.writeHead(401).end();
  let body = "";
  for await (const chunk of request) body += chunk;
  response.writeHead(200, { "content-type": "application/json" });
  response.end(JSON.stringify(route(JSON.parse(body))));
}).listen(port, "127.0.0.1", () => console.log(`worker on http://127.0.0.1:${port}`));
