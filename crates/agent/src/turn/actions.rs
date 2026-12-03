use actor_host::Run;
use serde::Serialize;
use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, BranchName, Call, CallId, Close, Command, Fork, NewCall, NodeId, Outcome, Reset,
};
use uuid::Uuid;

use super::said;
use crate::{
    CALL_TOOL, Context, MODEL, Message, ModelCall, Settings, State, TOOL_SEARCH, Tool, Turn, WAIT,
    search,
};

/// A decision's actions for its request, and the state to pass on. Each
/// call is made from the branch's tip, as the appends before it move it.
pub struct Actions {
    pub list: Vec<Action>,
    /// The branch's state from now on; none keeps it as it is.
    pub state: Option<Value>,
    branch: BranchName,
    /// The branch's agent.
    worker: String,
    request: CallId,
    tip: Option<NodeId>,
    /// The branch a detached subagent answers.
    reply_to: Option<BranchName>,
    /// The calls under the request in flight: kind, id and body.
    in_flight: Vec<(String, CallId, Value)>,
    closed: bool,
}

impl Actions {
    pub fn new(turn: &Turn) -> Self {
        let request = turn.request.as_ref();
        let reply_to = request.and_then(|request| request["reply_to"].as_str());
        let in_flight = turn.in_flight().into_iter();
        Self {
            list: Vec::new(),
            state: None,
            branch: turn.branch.name.clone(),
            worker: turn.branch.worker.clone(),
            request: turn.id.clone(),
            tip: turn.branch.tip.clone(),
            reply_to: reply_to.map(BranchName::from),
            in_flight: in_flight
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

    /// Asks the model if the request is idle.
    pub fn ask_if_idle(&mut self, call: &ModelCall) {
        if self.idle() {
            self.ask_model(call);
        }
    }

    /// The request waits for the worker: it is open, and nothing under it
    /// is in flight, as after the last tool result, or another worker's
    /// `interrupt`, or a reset.
    pub fn idle(&self) -> bool {
        self.in_flight.is_empty() && !self.closed
    }

    /// The node the next call is made from: the branch's tip, as the
    /// appends so far move it.
    pub fn tip(&self) -> Option<NodeId> {
        self.tip.clone()
    }

    /// Points the branch at node `tip`, or at none, so the next append
    /// starts a new root.
    pub fn reset(&mut self, tip: Option<NodeId>) {
        self.list.push(Action::Reset(Reset {
            branch: self.branch.clone(),
            tip: tip.clone(),
        }));
        self.tip = tip;
    }

    /// Asks agent `worker`'s model, with `call`, to summarise the path to
    /// node `at` as `task` says: forks a branch at `at`, and calls it, from
    /// `at`, with `{compact: true, task, call}`. Its request extends the
    /// one made from `at`, so it shares its cache.
    pub fn compact(&mut self, worker: &str, call: &ModelCall, task: &str, at: Option<NodeId>) {
        let branch = BranchName(Uuid::new_v4().to_string());
        self.list.push(Action::Fork(Fork {
            branch: branch.clone(),
            tip: at.clone(),
            worker: worker.into(),
        }));
        let body = json!({"compact": true, "task": task, "call": call});
        self.call_on(branch, BRANCH, body, at);
    }

    /// Appends the model's `answer`, then runs each tool call with the tool
    /// of that name in `settings`, or gives it a failed result if there is
    /// none. A `call_tool` runs as [`call_tool`](Self::call_tool) says.
    /// Subagents start as `state` says, up to `max_depth`, a forked one at
    /// the node before the answer. An answer with no tool calls finishes the
    /// request. Returns each `tool_search`'s result, to append.
    pub fn follow(
        &mut self,
        answer: &Message,
        settings: &Settings,
        state: &mut State,
        max_depth: u64,
    ) -> Vec<Message> {
        let before = self.tip.clone();
        self.append(answer);
        let tool_calls = answer.tool_calls();
        if tool_calls.is_empty() {
            self.finish(answer);
        }
        let mut found = Vec::new();
        for (id, name, arguments) in tool_calls {
            match settings.tool(name) {
                Some(tool) if tool.kind == BRANCH => {
                    let at = before.clone();
                    self.run_subagent(tool, id, &arguments, at, state, max_depth)
                }
                Some(tool) if tool.kind == WAIT => self.wait(tool, id, &arguments, state),
                Some(tool) if tool.kind == TOOL_SEARCH => {
                    found.push(search(id, &arguments, settings))
                }
                Some(tool) if tool.kind == CALL_TOOL => self.call_tool(id, &arguments, settings),
                Some(tool) => self.run_tool(tool, id, &arguments),
                None => self.append(&Message::failed(id, format!("no tool is named {name}"))),
            }
        }
        found
    }

    /// Runs the tool `settings` defers that the `call_tool` call `id` names
    /// in `arguments`, with the object `arguments.arguments`, as
    /// [`run_tool`] does. Otherwise the result fails.
    ///
    /// [`run_tool`]: Self::run_tool
    pub fn call_tool(&mut self, id: &str, arguments: &Value, settings: &Settings) {
        let name = arguments["name"].as_str().unwrap_or_default();
        let input = &arguments["arguments"];
        let failed = match settings.deferred().find(|tool| tool.name == name) {
            Some(tool) if input.is_object() => return self.run_tool(tool, id, input),
            Some(_) => format!("{CALL_TOOL} takes {name}'s arguments as an object"),
            None if settings.tool(name).is_some() => {
                format!("call {name} directly, not with {CALL_TOOL}")
            }
            None => format!("no tool is named {name}"),
        };
        self.append(&Message::failed(id, failed));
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
    /// sent the tool call, its depth, one below `state`'s, and what its
    /// path has shown: `state.shown` for a forked one, else 0. A forked one
    /// is sent `state.rules`, whose limits it keeps if it runs that model,
    /// and if it is this branch's agent, which keeps them whole,
    /// `state.settings`. A blocking
    /// one is called. A detached one is sent this branch as `reply_to`, its
    /// handle, the branch's name, is added to `state.working`, and a tool
    /// result naming it is appended at once. At `max_depth` none
    /// starts, and the result says so.
    pub fn run_subagent(
        &mut self,
        tool: &Tool,
        id: &str,
        arguments: &Value,
        at: Option<NodeId>,
        state: &mut State,
        max_depth: u64,
    ) {
        let name = arguments["agent"].as_str().unwrap_or(&tool.name);
        let Some(subagent) = tool.subagents.iter().find(|sub| sub.agent == name) else {
            return self.append(&Message::failed(id, format!("no subagent is named {name}")));
        };
        if state.depth >= max_depth {
            let refused = format!("{name} can't start: the depth limit, {max_depth}, is reached");
            return self.append(&Message::failed(id, refused));
        }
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
            "depth": state.depth + 1,
            "shown": if forked { state.shown } else { 0 },
        });
        if forked && let Some(rules) = &state.rules {
            body["rules"] = json!(rules);
            if subagent.agent == self.worker {
                body["settings"] = json!(state.settings);
            }
        }
        if !subagent.detached(arguments) {
            return self.call_on(handle, BRANCH, body, self.tip.clone());
        }
        body["reply_to"] = json!(self.branch);
        self.send(handle.clone(), body);
        state.working.push(handle.0.clone());
        let started = format!(
            "{name} is working on it as {handle}. Its answer will come as a message, \
             or call {WAIT} with handle {handle} to wait for it."
        );
        self.append(&Message::tool(id, started));
    }

    /// Waits for the detached subagent `arguments.handle` names, if it is
    /// in `state.working`. Otherwise the result fails at once.
    fn wait(&mut self, tool: &Tool, id: &str, arguments: &Value, state: &State) {
        let handle = arguments["handle"].as_str().unwrap_or_default();
        if state.working.iter().any(|working| working == handle) {
            return self.run_tool(tool, id, arguments);
        }
        let unknown = format!(
            "No subagent {handle} is working: its answer has come already, or there is none."
        );
        self.append(&Message::failed(id, unknown));
    }

    /// Answers every `wait` in flight whose subagent's answer waits in
    /// `queued`, the branch's queue: closes each such `wait` with the
    /// answer's text, closes the answer's request, merged into them, and
    /// takes the handle out of `state.working`. Returns each wait's tool
    /// result, to append.
    pub fn answer_waits(&mut self, queued: &[(Call, Value)], state: &mut State) -> Vec<Message> {
        let mut results = Vec::new();
        for (request, answer) in queued {
            let answer = &answer["subagent"];
            let Some(handle) = answer["handle"].as_str() else {
                continue;
            };
            let waits: Vec<(CallId, Value)> = self
                .in_flight
                .iter()
                .filter(|(kind, _, body)| kind == WAIT && body["arguments"]["handle"] == handle)
                .map(|(_, call, body)| (call.clone(), body.clone()))
                .collect();
            if waits.is_empty() {
                continue;
            }
            let ok = answer["outcome"] == "ok";
            let said = said(&answer["text"]);
            for (wait, body) in waits {
                self.list.push(Action::Close(match ok {
                    true => Close {
                        body: Some(json!(said)),
                        ..Close::new(wait.clone(), Outcome::Ok)
                    },
                    false => Close::failed(wait.clone(), &said, None),
                }));
                self.in_flight.retain(|(_, call, _)| call != &wait);
                let id = body["tool_call_id"].as_str().unwrap_or_default();
                results.push(match ok {
                    true => Message::tool(id, &said),
                    false => Message::failed(id, &said),
                });
            }
            let merged = Close::new(request.id.clone(), Outcome::Ok);
            self.list.push(Action::Close(merged));
            state.working.retain(|working| working != handle);
        }
        results
    }

    /// Makes a call of `kind`, such as an `interrupt`.
    pub fn call(&mut self, kind: &str, body: Value) {
        self.call_on(self.branch.clone(), kind, body, self.tip.clone());
    }

    fn call_on(&mut self, branch: BranchName, kind: &str, body: Value, from: Option<NodeId>) {
        let id = CallId(Uuid::new_v4().to_string());
        self.in_flight.push((kind.into(), id.clone(), body.clone()));
        self.list.push(Action::Call(NewCall {
            id,
            kind: kind.into(),
            branch,
            from,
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
        let text = said(&body);
        let close = Close {
            body: Some(body),
            ..Close::new(self.request.clone(), Outcome::Ok)
        };
        self.close(close, text);
    }

    /// Fails the request with `{message}`.
    pub fn fail(&mut self, reason: impl Into<String>) {
        let reason = reason.into();
        self.close(Close::failed(self.request.clone(), &reason, None), reason);
    }

    fn close(&mut self, close: Close, text: String) {
        if let Some(reply_to) = self.reply_to.clone() {
            let answer = json!({"subagent": {
                "handle": self.branch,
                "outcome": close.outcome,
                "text": text,
            }});
            self.send(reply_to, answer);
        }
        self.list.push(Action::Close(close));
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
        Err(reason) => {
            let failed = Close::failed(run.call.id.clone(), reason, None);
            Command::Act(Action::Close(failed))
        }
    }
}
