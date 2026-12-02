use actor_host::Run;
use serde::Serialize;
use serde_json::{Value, json};
use substructure::{Action, BranchName, CallId, Close, Command, NewCall, NodeId, Outcome};
use uuid::Uuid;

use crate::{MODEL, Message, ModelCall, Settings, Tool, Turn};

/// A decision's actions for its request, and the state to pass on. Each
/// call is made from the branch's tip, as the appends before it move it.
pub struct Actions {
    pub list: Vec<Action>,
    /// The branch's state from now on; none keeps it as it is.
    pub state: Option<Value>,
    branch: BranchName,
    request: CallId,
    tip: Option<NodeId>,
    in_flight: bool,
    closed: bool,
}

impl Actions {
    pub fn new(turn: &Turn) -> Self {
        Self {
            list: Vec::new(),
            state: None,
            branch: turn.branch.name.clone(),
            request: turn.id.clone(),
            tip: turn.branch.tip.clone(),
            in_flight: turn.in_flight(),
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
        if !self.in_flight && !self.closed {
            self.ask_model(call);
        }
    }

    /// Appends the model's `answer`, then runs each tool call with the tool
    /// of that name in `settings`, or gives it a failed result if there is
    /// none. An answer with no tool calls finishes the request.
    pub fn follow(&mut self, answer: &Message, settings: &Settings) {
        self.append(answer);
        let tool_calls = answer.tool_calls();
        if tool_calls.is_empty() {
            return self.finish(answer);
        }
        for (id, name, arguments) in tool_calls {
            match settings.tool(name) {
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

    /// Makes a call of `kind`, such as an `interrupt`.
    pub fn call(&mut self, kind: &str, body: Value) {
        self.list.push(Action::Call(NewCall {
            id: CallId(Uuid::new_v4().to_string()),
            kind: kind.into(),
            branch: self.branch.clone(),
            from: self.tip.clone(),
            body,
            ..Default::default()
        }));
        self.in_flight = true;
    }

    /// Closes the request with `body`.
    pub fn finish(&mut self, body: impl Serialize) {
        let body = serde_json::to_value(body).expect("plain data");
        self.close(Outcome::Ok, body);
    }

    pub fn fail(&mut self, reason: impl Into<Value>) {
        self.close(Outcome::Error, reason.into());
    }

    fn close(&mut self, outcome: Outcome, body: Value) {
        self.list.push(Action::Close(Close {
            body: Some(body),
            ..Close::new(self.request.clone(), outcome)
        }));
        self.closed = true;
    }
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
