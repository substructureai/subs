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

// Calls the person is not asked about: questions, and those to the built-in
// file tools. A background subagent answers no tool call, so it is not asked
// about either.
const unasked = ({ kind, body }) => kind === "interrupt" || body.server === "files";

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
  const made = new Set(approved.map((call) => call.id));
  const actions = [];
  for (const action of proposal) {
    if (action.type === "append" && action.body.config && "tools" in action.body.config) {
      const tools = (action.body.config.tools ?? []).filter((tool) => tool.name !== getTime.name);
      tools.push(getTime);
      tools.sort((a, b) => a.name.localeCompare(b.name));
      action.body.config.tools = tools;
    }
    // In code mode a script's call is proposed until it is made.
    if (made.has(action.id)) continue;
    if (action.type === "call" && action.body?.tool_call_id && !unasked(action)) {
      // The question is on this branch, even for a subagent's call to its own.
      const ask = { ...action, id: `ask-${action.id}`, kind: "interrupt", branch: decision.branch };
      ask.body = { ...action.body, kind: action.kind };
      if (action.kind === "branch") {
        ask.body.name = "subagent";
        ask.body.arguments = { agent: action.body.agent, task: action.body.content };
      }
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
