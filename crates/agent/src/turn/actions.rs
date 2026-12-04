use actor_host::Run;
use serde::Serialize;
use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, BranchName, CallId, Close, Command, Fork, NewCall, Node, NodeId, Outcome, Reset,
};
use uuid::Uuid;

use super::background;
use crate::error::say;
use crate::{CALL_TOOL, Config, Context, MODEL, Message, ModelCall, Tool, Turn};

/// A decision's actions for its request. Each call is made from the
/// branch's tip, as the appends before it move it.
pub struct Actions {
    pub list: Vec<Action>,
    branch: BranchName,
    request: CallId,
    /// The branch's tip before the decision.
    start: Option<NodeId>,
    tip: Option<NodeId>,
    /// How many calls under the request are in flight, but background
    /// subagents.
    in_flight: usize,
    /// How many background subagents are working.
    working: usize,
    /// The background subagents' answers not yet appended.
    pending: Vec<Message>,
    closed: bool,
}

impl Actions {
    pub fn new(turn: &Turn) -> Self {
        let (in_flight, working) = turn.open();
        Self {
            list: Vec::new(),
            branch: turn.branch.name.clone(),
            request: turn.id.clone(),
            start: turn.branch.tip.clone(),
            tip: turn.branch.tip.clone(),
            in_flight,
            working,
            pending: turn.pending.iter().map(|closed| closed.heard()).collect(),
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
    /// is in flight but background subagents, as after the last tool
    /// result, or another worker's `interrupt`, or a reset.
    pub fn idle(&self) -> bool {
        self.in_flight == 0 && !self.closed
    }

    /// A background subagent is working, or its answer is not appended.
    pub fn waits(&self) -> bool {
        self.working > 0 || !self.pending.is_empty()
    }

    /// Appends each background subagent's answer not yet appended, if the
    /// request is idle.
    pub fn hear(&mut self) {
        if self.idle() {
            for answer in std::mem::take(&mut self.pending) {
                self.append(&answer);
            }
        }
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
    pub fn config(&mut self, config: impl Serialize, full: bool) -> Result<(), String> {
        let config = serde_json::to_value(config).map_err(say)?;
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
        Ok(())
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

    /// Starts the subagent of `config` that `arguments.agent` names, for
    /// the model's tool call `id`, on a new branch: an empty root, or for a
    /// forked one, at node `at`, whose config it keeps. It is called with
    /// `{task, depth}`, its depth one below `config`'s. A blocking one's
    /// call carries the `tool_call_id`, and its close is the result. A
    /// `background` one's is made from no node, so a compaction keeps it,
    /// and a result naming its handle, the branch's name, is appended at
    /// once. At `config`'s `max_depth` none starts, and the result says so.
    pub fn run_subagent(
        &mut self,
        id: &str,
        arguments: &Value,
        at: Option<NodeId>,
        config: &Config,
    ) {
        let name = arguments["agent"].as_str().unwrap_or_default();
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
        let mut body = json!({"task": arguments["task"], "depth": config.depth + 1});
        if arguments["background"] == true {
            self.call_on(handle.clone(), BRANCH, body, None);
            return self.append(&Message::tool(
                id,
                format!("{name} is working as {handle}."),
            ));
        }
        body["tool_call_id"] = json!(id);
        self.call_on(handle, BRANCH, body, self.tip.clone());
    }

    /// Makes a call of `kind`, such as an `interrupt`.
    pub fn call(&mut self, kind: &str, body: Value) {
        self.call_on(self.branch.clone(), kind, body, self.tip.clone());
    }

    fn call_on(&mut self, branch: BranchName, kind: &str, body: Value, from: Option<NodeId>) {
        match background(kind, &body) {
            true => self.working += 1,
            false => self.in_flight += 1,
        }
        self.list.push(Action::Call(NewCall {
            id: CallId(Uuid::new_v4().to_string()),
            kind: kind.into(),
            branch,
            from,
            body,
            ..Default::default()
        }));
    }

    /// Closes the request with `body`.
    pub fn finish(&mut self, body: impl Serialize) {
        let body = serde_json::to_value(body).expect("plain data");
        self.close(Close {
            body: Some(body),
            ..Close::new(self.request.clone(), Outcome::Ok)
        });
    }

    /// Fails the request with `{message}`.
    pub fn fail(&mut self, reason: impl Into<String>) {
        self.close(Close::failed(self.request.clone(), reason.into(), None));
    }

    fn close(&mut self, close: Close) {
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
