use actor_host::Run;
use serde::Serialize;
use serde_json::{Value, json};
use substructure::{Action, BranchName, CallId, Close, Command, NewCall, NodeId, Outcome};
use uuid::Uuid;

use crate::{MODEL, Message, ModelCall, Tool, Turn};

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
        }
    }

    pub fn tip(&self) -> Option<&NodeId> {
        self.tip.as_ref()
    }

    /// A call under the request is open, or made here.
    pub fn in_flight(&self) -> bool {
        self.in_flight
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

    /// Runs `tool` for the model's tool call `id`.
    pub fn run_tool(&mut self, tool: &Tool, id: &str, arguments: &Value) {
        let mut body = json!({"name": tool.name, "arguments": arguments});
        if let Some(server) = &tool.server {
            body["server"] = json!(server);
        }
        let call = CallId(format!("{}:{id}", Uuid::new_v4()));
        self.make(call, &tool.kind, body);
    }

    /// Makes a call of `kind`, such as an `interrupt`.
    pub fn call(&mut self, kind: &str, body: Value) {
        self.make(CallId(Uuid::new_v4().to_string()), kind, body);
    }

    fn make(&mut self, id: CallId, kind: &str, body: Value) {
        self.list.push(Action::Call(NewCall {
            id,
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
    }
}

/// The model's id for the tool call that call `id` runs.
pub fn tool_call_id(id: &CallId) -> &str {
    id.0.split_once(':').map_or("", |(_, id)| id)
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
