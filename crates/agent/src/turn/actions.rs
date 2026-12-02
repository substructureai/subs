use actor_host::Run;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, BranchName, Call, CallId, Close, Command, Fork, NewCall, NodeId, Outcome,
};
use uuid::Uuid;

use crate::turn::text;
use crate::{Context, MODEL, Message, ModelCall, Part, Settings, Tool, Turn, WAIT};

/// A decision's actions for its request, and the state to pass on. Each
/// call is made from the branch's tip, as the appends before it move it.
pub struct Actions {
    pub list: Vec<Action>,
    /// The branch's state from now on; none keeps it as it is.
    pub state: Option<Value>,
    /// The base64 bytes of the images and PDFs shown on the branch, which a
    /// forked subagent's path holds too.
    pub shown: u64,
    branch: BranchName,
    request: CallId,
    tip: Option<NodeId>,
    depth: u64,
    /// The branch a detached subagent answers.
    reply_to: Option<BranchName>,
    /// The calls under the request in flight: kind, id and body.
    in_flight: Vec<(String, CallId, Value)>,
    closed: bool,
}

impl Actions {
    pub fn new(turn: &Turn) -> Self {
        Self {
            list: Vec::new(),
            state: None,
            shown: 0,
            branch: turn.branch.name.clone(),
            request: turn.id.clone(),
            tip: turn.branch.tip.clone(),
            depth: turn.depth(),
            reply_to: turn.request.as_ref().and_then(|request| {
                let reply_to = request["reply_to"].as_str()?;
                Some(BranchName::from(reply_to))
            }),
            in_flight: turn
                .in_flight()
                .into_iter()
                .map(|(call, body)| (call.kind, call.id, body))
                .collect(),
            closed: false,
        }
    }

    pub fn append(&mut self, message: &Message) {
        let node = NodeId(Uuid::new_v4().to_string());
        self.list.push(Action::Append {
            node: node.clone(),
            body: serde_json::to_value(message).expect("plain data"),
        });
        self.tip = Some(node);
    }

    pub fn ask_model(&mut self, call: &ModelCall) {
        let body = serde_json::to_value(call).expect("plain data");
        self.call(MODEL, body);
    }

    /// Asks the model if the request waits for the worker: it is open, and
    /// nothing under it is in flight, as after the last tool result, or
    /// another worker's `interrupt`, or a reset.
    pub fn ask_if_idle(&mut self, call: &ModelCall) {
        if self.in_flight.is_empty() && !self.closed {
            self.ask_model(call);
        }
    }

    /// Appends the model's `answer`, then runs each tool call with the tool
    /// of that name in `settings`, or gives it a failed result if there is
    /// none. A forked subagent starts at the node before the answer. An
    /// answer with no tool calls finishes the request.
    pub fn follow(&mut self, answer: &Message, settings: &Settings) {
        let before = self.tip.clone();
        self.append(answer);
        let tool_calls = answer.tool_calls();
        if tool_calls.is_empty() {
            return self.finish(answer);
        }
        for (id, name, arguments) in tool_calls {
            match settings.tool(name) {
                Some(tool) if tool.kind == BRANCH => {
                    self.run_subagent(tool, id, arguments, before.clone())
                }
                Some(tool) => self.run_tool(tool, id, arguments),
                None => self.append(&Message::failed(id, format!("no tool is named {name}"))),
            }
        }
    }

    /// Runs `tool` for the model's tool call `id`, as a call of the tool's
    /// kind.
    pub fn run_tool(&mut self, tool: &Tool, id: &str, arguments: &Value) {
        let mut body = json!({"name": tool.name, "arguments": arguments, "tool_call_id": id});
        if let Some(server) = &tool.server {
            body["server"] = json!(server);
        }
        self.call(&tool.kind, body);
    }

    /// Runs the subagent of `tool` that `arguments` name, or else the one
    /// the tool is named after, for the model's tool call `id`, on a new
    /// branch: an empty root, or for a forked one, at node `at`. It is
    /// sent the tool call, its depth, one below this branch's, and what
    /// its path has shown: `shown` for a forked one, else 0. A blocking
    /// one is called. A detached one is sent this branch as `reply_to`,
    /// and the tool result, naming the branch as its handle, is appended
    /// at once.
    pub fn run_subagent(&mut self, tool: &Tool, id: &str, arguments: &Value, at: Option<NodeId>) {
        let name = arguments["agent"].as_str().unwrap_or(&tool.name);
        let Some(subagent) = tool.subagents.iter().find(|sub| sub.agent == name) else {
            return self.append(&Message::failed(id, format!("no subagent is named {name}")));
        };
        let handle = BranchName(Uuid::new_v4().to_string());
        let forked = subagent.context == Context::Fork;
        self.list.push(Action::Fork(Fork {
            branch: handle.clone(),
            tip: at.filter(|_| forked),
            worker: subagent.agent.clone(),
        }));
        let mut body = json!({
            "name": tool.name,
            "arguments": arguments,
            "tool_call_id": id,
            "depth": self.depth + 1,
            "shown": if forked { self.shown } else { 0 },
        });
        if !subagent.detached(arguments) {
            return self.call_on(handle, BRANCH, body);
        }
        body["reply_to"] = json!(self.branch);
        self.send(handle.clone(), body);
        let started = format!(
            "{name} is working on it as {handle}. Its answer will come as a message, \
             or call {WAIT} with handle {handle} to wait for it."
        );
        self.append(&Message::tool(id, started));
    }

    /// Answers each `wait` in flight whose subagent's answer waits in
    /// `queued`, the branch's queue: closes that request, merged into the
    /// `wait`, and closes the `wait` with the answer's text, appended as its
    /// tool result.
    pub fn answer_waits(&mut self, queued: &[(Call, Value)]) {
        let mut queued: Vec<&(Call, Value)> = queued.iter().collect();
        let in_flight = self.in_flight.clone();
        let waits = in_flight.iter().filter(|(kind, ..)| kind == WAIT);
        for (_, wait, body) in waits {
            let handle = &body["arguments"]["handle"];
            let found = queued.iter().position(|(_, queued)| {
                queued["subagent"]["handle"] == *handle && handle.is_string()
            });
            let Some((request, answer)) = found.map(|at| queued.remove(at)) else {
                continue;
            };
            let answer = &answer["subagent"];
            let (ok, said) = (answer["outcome"] == "ok", text(&answer["text"]));
            let outcome = if ok { Outcome::Ok } else { Outcome::Error };
            self.list
                .push(Action::Close(Close::new(request.id.clone(), Outcome::Ok)));
            self.list.push(Action::Close(Close {
                body: Some(json!(said)),
                ..Close::new(wait.clone(), outcome)
            }));
            let id = body["tool_call_id"].as_str().unwrap_or_default();
            let result = if ok {
                Message::tool(id, said)
            } else {
                Message::failed(id, said)
            };
            self.append(&result);
            self.in_flight.retain(|(_, call, _)| call != wait);
        }
    }

    /// Makes a call of `kind`, such as an `interrupt`.
    pub fn call(&mut self, kind: &str, body: Value) {
        self.call_on(self.branch.clone(), kind, body);
    }

    fn call_on(&mut self, branch: BranchName, kind: &str, body: Value) {
        let id = CallId(Uuid::new_v4().to_string());
        self.in_flight.push((kind.into(), id.clone(), body.clone()));
        self.list.push(Action::Call(NewCall {
            id,
            kind: kind.into(),
            branch,
            from: self.tip.clone(),
            body,
            ..Default::default()
        }));
    }

    /// Sends `branch` a request with `body`, which starts its own tree.
    fn send(&mut self, branch: BranchName, body: Value) {
        self.list.push(Action::Send(NewCall {
            id: CallId(Uuid::new_v4().to_string()),
            kind: BRANCH.into(),
            branch,
            body,
            ..Default::default()
        }));
    }

    /// Closes the request with `body`. A detached subagent's also sends its
    /// answer to the branch it was started from.
    pub fn finish(&mut self, body: impl Serialize) {
        let body = serde_json::to_value(body).expect("plain data");
        self.close(Outcome::Ok, body);
    }

    pub fn fail(&mut self, reason: impl Into<Value>) {
        self.close(Outcome::Error, reason.into());
    }

    fn close(&mut self, outcome: Outcome, body: Value) {
        if let Some(reply_to) = self.reply_to.clone() {
            let answer = json!({"subagent": {
                "handle": self.branch,
                "outcome": outcome,
                "text": said(&body),
            }, "depth": self.depth.saturating_sub(1)});
            self.send(reply_to, answer);
        }
        self.list.push(Action::Close(Close {
            body: Some(body),
            ..Close::new(self.request.clone(), outcome)
        }));
        self.closed = true;
    }
}

/// The text of a request's close: a message's text parts, one a line, or
/// its text.
fn said(body: &Value) -> String {
    let Ok(message) = Message::deserialize(body) else {
        return text(body);
    };
    let parts = message.content.iter().filter_map(|part| match part {
        Part::Text { text, .. } => Some(text.as_str()),
        _ => None,
    });
    parts.collect::<Vec<_>>().join("\n")
}

/// What a worker answers the decision `run` asks for: `decided`'s actions,
/// or the decision closed with the reason it failed.
pub fn command(run: &Run, decided: Result<Actions, String>) -> Command {
    match decided {
        Ok(actions) => Command::Decide {
            call: run.call.id.clone(),
            actions: actions.list,
            state: actions.state,
        },
        Err(reason) => Command::Act(Action::Close(Close {
            body: Some(json!(reason)),
            ..Close::new(run.call.id.clone(), Outcome::Error)
        })),
    }
}
