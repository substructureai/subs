use actor_host::Run;
use serde::Serialize;
use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, BranchName, Call, CallId, Close, Command, Fork, NewCall, Node, NodeId, Outcome,
    Reset,
};
use uuid::Uuid;

use super::said;
use crate::error::say;
use crate::{CALL_TOOL, Config, Context, MODEL, Message, ModelCall, Tool, Turn, WAIT};

/// A decision's actions for its request. Each call is made from the
/// branch's tip, as the appends before it move it.
pub struct Actions {
    pub list: Vec<Action>,
    branch: BranchName,
    request: CallId,
    /// The branch's tip before the decision.
    start: Option<NodeId>,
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
            branch: turn.branch.name.clone(),
            request: turn.id.clone(),
            start: turn.branch.tip.clone(),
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

    /// The nodes on the path to the tip, as the appends and resets so far
    /// move it, in `run`'s session.
    pub async fn nodes(&self, run: &Run) -> Result<Vec<Node>, String> {
        let path = async |tip: Option<&NodeId>| match tip {
            Some(tip) => run.host.path(&run.session, tip).await.map_err(say),
            None => Ok(Vec::new()),
        };
        let mut nodes = path(self.start.as_ref()).await?;
        for action in &self.list {
            match action {
                Action::Append { node, body } => nodes.push(Node {
                    id: node.clone(),
                    parent: nodes.last().map(|last| last.id.clone()),
                    body: body.clone(),
                    depth: nodes.len(),
                }),
                Action::Reset(Reset { tip, .. }) => {
                    match nodes.iter().position(|node| Some(&node.id) == tip.as_ref()) {
                        Some(at) => nodes.truncate(at + 1),
                        None => nodes = path(tip.as_ref()).await?,
                    }
                }
                _ => {}
            }
        }
        Ok(nodes)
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

    /// Appends a config node: `{"config": config, "full": true}` for a
    /// whole config, or without `full`, an update of the fields `config`
    /// has. See [`fold`](crate::fold).
    pub fn config(&mut self, config: impl Serialize, full: bool) {
        let config = serde_json::to_value(config).expect("plain data");
        let mut body = json!({ "config": config });
        if full {
            body["full"] = json!(true);
        }
        let node = NodeId(Uuid::new_v4().to_string());
        self.list.push(Action::Append {
            node: node.clone(),
            body,
        });
        self.tip = Some(node);
    }

    /// Runs the tool `config` defers that the `call_tool` call `id` names
    /// in `arguments`, with the object `arguments.arguments`, as
    /// [`run_tool`] does. Otherwise the result fails.
    ///
    /// [`run_tool`]: Self::run_tool
    pub fn call_tool(&mut self, id: &str, arguments: &Value, config: &Config) {
        let name = arguments["name"].as_str().unwrap_or_default();
        let input = &arguments["arguments"];
        let failed = match config.deferred.iter().find(|tool| tool.name == name) {
            Some(tool) if input.is_object() => return self.run_tool(tool, id, input),
            Some(_) => format!("{CALL_TOOL} takes {name}'s arguments as an object"),
            None if config.tool(name).is_some() => {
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

    /// Runs the subagent of `config` that `arguments` name, or else the one
    /// `tool` is named after, for the model's tool call `id`, on a new
    /// branch: an empty root, or for a forked one, at node `at`, whose
    /// config it keeps. It is sent the tool call and its depth, one below
    /// `config`'s. A blocking one is called. A detached one is sent this
    /// branch as `reply_to`, and a tool result naming its handle, the
    /// branch's name, is appended at once, with the handle as `subagent`.
    /// At `config`'s `max_depth` none starts, and the result says so.
    pub fn run_subagent(
        &mut self,
        tool: &Tool,
        id: &str,
        arguments: &Value,
        at: Option<NodeId>,
        config: &Config,
    ) {
        let name = arguments["agent"].as_str().unwrap_or(&tool.name);
        let Some(subagent) = config.subagents.iter().find(|sub| sub.agent == name) else {
            return self.append(&Message::failed(id, format!("no subagent is named {name}")));
        };
        let max_depth = config.max_depth;
        if config.depth >= max_depth {
            let refused = format!("{name} can't start: the depth limit, {max_depth}, is reached");
            return self.append(&Message::failed(id, refused));
        }
        let handle = BranchName(Uuid::new_v4().to_string());
        self.list.push(Action::Fork(Fork {
            branch: handle.clone(),
            tip: at.filter(|_| subagent.context == Context::Fork),
            worker: subagent.agent.clone(),
        }));
        let mut body = json!({
            "name": tool.name,
            "arguments": arguments,
            "tool_call_id": id,
            "depth": config.depth + 1,
        });
        if !subagent.detached(arguments) {
            return self.call_on(handle, BRANCH, body, self.tip.clone());
        }
        body["reply_to"] = json!(self.branch);
        self.send(handle.clone(), body);
        let started = format!(
            "{name} is working on it as {handle}. Its answer will come as a message, \
             or call {WAIT} with handle {handle} to wait for it."
        );
        self.append(&Message {
            subagent: Some(handle.0),
            ..Message::tool(id, started)
        });
    }

    /// Waits for the detached subagent `arguments.handle` names, if it is
    /// working: the tool result that started it is the only node on the
    /// path, in `run`'s session, that names it. Otherwise the result fails
    /// at once.
    pub async fn wait(
        &mut self,
        run: &Run,
        tool: &Tool,
        id: &str,
        arguments: &Value,
    ) -> Result<(), String> {
        let handle = arguments["handle"].as_str().unwrap_or_default();
        let nodes = self.nodes(run).await?;
        let mut naming = nodes.iter().filter(|node| node.body["subagent"] == handle);
        let started = naming
            .next()
            .is_some_and(|node| node.body["role"] == "tool");
        if started && naming.next().is_none() {
            self.run_tool(tool, id, arguments);
            return Ok(());
        }
        let unknown = format!(
            "No subagent {handle} is working: its answer has come already, or there is none."
        );
        self.append(&Message::failed(id, unknown));
        Ok(())
    }

    /// Answers every `wait` in flight whose subagent's answer waits in
    /// `queued`, the branch's queue: closes each such `wait` with the
    /// answer's text, and closes the answer's request, merged into them.
    /// Returns each wait's tool result, naming the handle, to append.
    pub fn answer_waits(&mut self, queued: &[(Call, Value)]) -> Vec<Message> {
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
                let result = match ok {
                    true => Message::tool(id, &said),
                    false => Message::failed(id, &said),
                };
                results.push(Message {
                    subagent: Some(handle.to_owned()),
                    ..result
                });
            }
            let merged = Close::new(request.id.clone(), Outcome::Ok);
            self.list.push(Action::Close(merged));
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
            state: None,
        },
        Err(reason) => {
            let failed = Close::failed(run.call.id.clone(), reason, None);
            Command::Act(Action::Close(failed))
        }
    }
}
