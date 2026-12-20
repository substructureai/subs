// A client that offers the agent a tool it runs itself, local_time, and
// answers each call to it. Node 22 or later, no dependencies.
//
//   node client.mjs "What time is it here?"
import { randomUUID } from "node:crypto";

const url = process.env.SUBS_URL ?? "http://127.0.0.1:4000";
const session = randomUUID();
const headers = { "content-type": "application/json" };
if (process.env.SUBS_API_KEY) headers.authorization = `Bearer ${process.env.SUBS_API_KEY}`;

const act = async (action) => {
  const response = await fetch(`${url}/sessions/${session}`, { method: "POST", headers, body: JSON.stringify(action) });
  if (!response.ok) throw new Error(`${response.status} ${await response.text()}`);
};

const localTime = {
  name: "local_time",
  description: "The time and time zone where the user is.",
  input_schema: { type: "object", properties: {} },
};

// The tools, then the question: each a request to main, worked on in turn.
const turn = `turn-${randomUUID()}`;
const owner = "me";
const body = { agent: "default", config: { tools: [localTime] } };
await act({ type: "send", id: `tools-${randomUUID()}`, kind: "branch", branch: "main", owner, body });
await act({ type: "send", id: turn, kind: "branch", branch: "main", body: { content: process.argv[2] ?? "What time is it here?" } });

const stream = await fetch(`${url}/sessions/${session}/events?since=0`, { headers: { ...headers, accept: "text/event-stream" } });
let buffer = "";
for await (const chunk of stream.body.pipeThrough(new TextDecoderStream())) {
  buffer += chunk;
  const lines = buffer.split("\n");
  buffer = lines.pop();
  for (const line of lines) {
    if (!line.startsWith("data: ")) continue;
    const event = JSON.parse(line.slice(6));
    if (event.type === "call.opened" && event.call.kind === "client") {
      const { timeZone } = Intl.DateTimeFormat().resolvedOptions();
      const now = `${new Date().toLocaleString()} (${timeZone})`;
      await act({ type: "close", call: event.call.id, outcome: "ok", body: now });
    }
    if (event.type === "call.closed" && event.call.id === turn) {
      const text = event.body?.content?.filter((part) => part.type === "text").map((part) => part.text);
      console.log(text?.join("") ?? `${event.outcome}: ${event.body?.message}`);
      process.exit(0);
    }
  }
}
