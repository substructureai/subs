// Chat with an agent on subs, in a terminal. Node 22 or later, no dependencies.
//
//   node chat.mjs [AGENT]
//
// SUBS_URL (default http://127.0.0.1:4000), SUBS_API_KEY, SUBS_OWNER (default
// "me") and SUBS_SESSION (default a new one) say where and as whom.
import { randomUUID } from "node:crypto";
import { createInterface } from "node:readline/promises";

const url = process.env.SUBS_URL ?? "http://127.0.0.1:4000";
const owner = process.env.SUBS_OWNER ?? "me";
const session = process.env.SUBS_SESSION ?? randomUUID();
const agent = process.argv[2] ?? "default";
const headers = { "content-type": "application/json" };
if (process.env.SUBS_API_KEY) headers.authorization = `Bearer ${process.env.SUBS_API_KEY}`;

const terminal = createInterface({ input: process.stdin, output: process.stdout });
terminal.on("close", () => process.exit(0));
const act = async (action) => {
  const response = await fetch(`${url}/sessions/${session}`, { method: "POST", headers, body: JSON.stringify(action) });
  if (!response.ok) throw new Error(`${response.status} ${await response.text()}`);
};

// Each event and progress update on the session, from the start.
async function* stream() {
  const response = await fetch(`${url}/sessions/${session}/events?since=0`, {
    headers: { ...headers, accept: "text/event-stream" },
  });
  if (!response.ok) throw new Error(`${response.status} ${await response.text()}`);
  let buffer = "";
  let kind = "event";
  for await (const chunk of response.body.pipeThrough(new TextDecoderStream())) {
    buffer += chunk;
    const lines = buffer.split("\n");
    buffer = lines.pop();
    for (const line of lines) {
      if (line.startsWith("event: ")) kind = line.slice(7);
      if (line.startsWith("data: ")) yield { kind, data: JSON.parse(line.slice(6)) };
      if (line === "") kind = "event";
    }
  }
}

let turn = 0;
const send = (content) =>
  act({ type: "send", id: `turn-${++turn}-${randomUUID()}`, kind: "branch", branch: "main", owner, body: turn === 1 ? { agent, content } : { content } });

console.log(`Session ${session}. Ctrl-D to quit.`);
const first = await terminal.question("> ").catch(() => null);
if (!first) process.exit(0);
await send(first);

const shown = new Set(); // main's model calls, whose text is shown
for await (const { kind, data } of stream()) {
  if (kind === "progress") {
    if (!shown.has(data.call)) continue;
    if (data.body.text) process.stdout.write(data.body.text);
    if (data.body.restart) process.stdout.write("\n(trying again)\n");
    continue;
  }
  const { type, call, body, outcome } = data;
  if (type === "call.opened" && call.kind === "model" && call.branch === "main") shown.add(call.id);
  if (type === "call.opened" && call.kind === "interrupt") {
    const { name, arguments: args } = body;
    const yes = await terminal.question(`\nRun ${name} with ${JSON.stringify(args)}? [y/N] `);
    const approved = yes.trim().toLowerCase().startsWith("y");
    await act({ type: "close", call: call.id, outcome: approved ? "ok" : "error", body: approved ? {} : { message: "The person said no." } });
  }
  if (type === "call.closed" && call.kind === "branch" && call.maker === null && call.branch === "main") {
    if (outcome !== "ok") console.log(`\n(${outcome}: ${body?.message ?? ""})`);
    const next = await terminal.question("\n> ").catch(() => null);
    if (!next) process.exit(0);
    await send(next);
  }
}
