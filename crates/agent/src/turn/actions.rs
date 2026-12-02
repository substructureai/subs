use actor_host::Run;
use serde::Serialize;
use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, BranchName, CallId, Close, Command, Fork, NewCall, NodeId, Outcome,
};
use uuid::Uuid;

use crate::{Context, MODEL, Message, ModelCall, Settings, Tool, Turn};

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
    in_flight: bool,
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
                    self.call_subagent(tool, id, arguments, before.clone())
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

    /// Calls subagent `tool`, the agent it is named after, for the model's
    /// tool call `id`, on a new branch: an empty root, or for a forked one,
    /// at node `at`. It is called with the tool call, its depth, one below
    /// this branch's, and what its path has shown: `shown` for a forked
    /// one, else 0.
    pub fn call_subagent(&mut self, tool: &Tool, id: &str, arguments: &Value, at: Option<NodeId>) {
        let branch = BranchName(Uuid::new_v4().to_string());
        let forked = tool.context == Some(Context::Fork);
        let tip = at.filter(|_| forked);
        self.list.push(Action::Fork(Fork {
            branch: branch.clone(),
            tip,
            worker: tool.name.clone(),
        }));
        let body = json!({
            "name": tool.name,
            "arguments": arguments,
            "tool_call_id": id,
            "depth": self.depth + 1,
            "shown": if forked { self.shown } else { 0 },
        });
        self.call_on(branch, BRANCH, body);
    }

    /// Makes a call of `kind`, such as an `interrupt`.
    pub fn call(&mut self, kind: &str, body: Value) {
        self.call_on(self.branch.clone(), kind, body);
    }

    fn call_on(&mut self, branch: BranchName, kind: &str, body: Value) {
        self.list.push(Action::Call(NewCall {
            id: CallId(Uuid::new_v4().to_string()),
            kind: kind.into(),
            branch,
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
