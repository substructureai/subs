use serde::Serialize;
use serde_json::{Value, json};
use substructure::{
    Action, BRANCH, BranchName, CallId, Close, Command, Fork, NewCall, Node, NodeId, Outcome, Reset,
};
use substructure_host::Run;
use uuid::Uuid;

use super::background;
use crate::error::say;
use crate::{
    CALL_TOOL, Config, DEFAULT, MCP, MODEL, Message, ModelCall, Part, RUN_CODE, Subagent,
    TOOL_SEARCH, Tool, Turn, check, code, prompts, search,
};

/// A decision's actions for its request. Each call is made from the
/// branch's tip, as the appends before it move it.
pub struct Actions {
    pub list: Vec<Action>,
    branch: BranchName,
    worker: String,
    request: CallId,
    tip: Option<NodeId>,
    /// How many calls under the request are in flight, but background
    /// subagents.
    in_flight: usize,
    /// How many background subagents are working.
    working: usize,
    /// A background subagent's answer is not yet appended.
    pending: bool,
    closed: bool,
}

impl Actions {
    pub fn new(turn: &Turn) -> Self {
        let (in_flight, working) = turn.open();
        Self {
            list: Vec::new(),
            branch: turn.branch.name.clone(),
            worker: turn.branch.worker.clone(),
            request: turn.id.clone(),
            tip: turn.branch.tip.clone(),
            in_flight,
            working,
            pending: !turn.pending.is_empty(),
            closed: false,
        }
    }

    pub fn append(&mut self, message: &Message) -> Result<(), String> {
        self.push(serde_json::to_value(message).map_err(say)?);
        Ok(())
    }

    fn push(&mut self, body: Value) {
        let node = NodeId(Uuid::new_v4().to_string());
        self.list.push(Action::Append {
            node: node.clone(),
            body,
        });
        self.tip = Some(node);
    }

    pub fn ask_model(&mut self, call: &ModelCall) -> Result<(), String> {
        let body = serde_json::to_value(call).map_err(say)?;
        self.call(MODEL, body);
        Ok(())
    }

    /// The request waits for the worker: it is open, and nothing under it
    /// is in flight but background subagents, as after the last tool
    /// result, or another worker's `interrupt`, or a reset.
    pub fn idle(&self) -> bool {
        self.in_flight == 0 && !self.closed
    }

    /// A background subagent is working, or its answer is not appended.
    pub fn waits(&self) -> bool {
        self.working > 0 || self.pending
    }

    /// The node the next call is made from: the branch's tip, as the
    /// appends so far move it.
    pub fn tip(&self) -> Option<NodeId> {
        self.tip.clone()
    }

    /// The nodes on the path to the tip, as the appends and resets so far
    /// move it from `turn`'s, in `run`'s session. Only a reset to a node off
    /// the path reads it.
    pub async fn nodes(&self, run: &Run, turn: &Turn) -> Result<Vec<Node>, String> {
        let mut nodes = turn.nodes.clone();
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
                        None => nodes = super::nodes(run, tip.as_ref()).await?,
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

    /// Asks for a summary of the path to node `at`, as `task` says: forks a
    /// branch there with the branch's worker, and calls it with `task` as
    /// its message and `config`'s `compaction` as its config, with
    /// `compact_at` 0, so it never compacts the path it is to summarise, and
    /// no `max_model_calls`.
    /// With no other model, its model call extends the one made from `at`,
    /// so it shares its cache. See [`Closed::summary`].
    ///
    /// [`Closed::summary`]: crate::Closed::summary
    pub fn compact(&mut self, task: &str, at: NodeId, config: &Config) {
        let branch = BranchName(Uuid::new_v4().to_string());
        self.list.push(Action::Fork(Fork {
            branch: branch.clone(),
            tip: Some(at.clone()),
            worker: self.worker.clone(),
        }));
        let mut patch = config.compaction.clone();
        patch.insert("compact_at".into(), json!(0));
        if config.max_model_calls.is_some() {
            patch.insert("max_model_calls".into(), Value::Null);
        }
        let body = json!({"content": task, "config": patch});
        self.call_on(branch, BRANCH, body, Some(at));
    }

    /// Appends a config node, `{"config": patch}`. See [`fold`](crate::fold).
    pub fn config(&mut self, patch: impl Serialize) -> Result<(), String> {
        let patch = serde_json::to_value(patch).map_err(say)?;
        self.push(json!({ "config": patch }));
        Ok(())
    }

    /// Appends the model's `answer`, then runs each tool call with the tool
    /// of that name in `config`, sent or deferred, or gives it a failed
    /// result if there is none. A `call_tool` runs as
    /// [`Self::call_tool`] says, and a `tool_search` is answered with
    /// [`search`]. A call whose arguments, or a `call_tool`'s for the tool
    /// it names, fail [`check`] runs nothing, and its result says why. Nor
    /// does the call the answer was cut off in. A
    /// forked subagent starts at the node before the answer. An answer with
    /// no tool calls finishes the request, unless it
    /// [`waits`](Self::waits) for a background subagent.
    pub fn follow(&mut self, answer: &Message, config: &Config) -> Result<(), String> {
        let before = self.tip();
        self.append(answer)?;
        let tool_calls = answer.tool_calls();
        if tool_calls.is_empty() && !self.waits() {
            self.finish(answer)?;
        }
        let cut = answer.cut_call();
        for (id, name, arguments) in tool_calls {
            if cut == Some(id) {
                self.append(&Message::failed(id, prompts::CALL_CUT_OFF))?;
                continue;
            }
            if config.codemode.is_some() {
                if name != RUN_CODE {
                    self.append(&Message::failed(id, code::direct(name, config)))?;
                }
                continue;
            }
            let Some(tool) = config.tool(name) else {
                self.append(&Message::failed(id, prompts::no_tool(name)))?;
                continue;
            };
            let named = config
                .deferred
                .iter()
                .find(|t| arguments["name"] == t.name.as_str());
            let checked = check(tool, &arguments).and_then(|()| match named {
                Some(named) if tool.kind == CALL_TOOL => check(named, &arguments["arguments"]),
                _ => Ok(()),
            });
            if let Err(wrong) = checked {
                self.append(&Message::failed(id, wrong))?;
                continue;
            }
            match tool.kind.as_str() {
                BRANCH => self.run_subagent(id, &arguments, before.clone(), config)?,
                TOOL_SEARCH => {
                    let found = search(id, &arguments, config);
                    self.answered_tool(tool, id, &arguments, &found.content)?;
                    self.append(&found)?;
                }
                CALL_TOOL => self.call_tool(id, &arguments, config)?,
                _ => self.run_tool(tool, id, &arguments),
            }
        }
        Ok(())
    }

    /// Runs the tool `config` defers that the `call_tool` call `id` names
    /// in `arguments`, with the object `arguments.arguments`, as
    /// [`run_tool`] does. Otherwise the result fails.
    ///
    /// [`run_tool`]: Self::run_tool
    pub fn call_tool(
        &mut self,
        id: &str,
        arguments: &Value,
        config: &Config,
    ) -> Result<(), String> {
        let name = arguments["name"].as_str().unwrap_or_default();
        let input = &arguments["arguments"];
        let failed = match config.deferred.iter().find(|tool| tool.name == name) {
            Some(tool) if input.is_object() => {
                self.run_tool(tool, id, input);
                return Ok(());
            }
            Some(_) => prompts::not_an_object(name),
            None if config.tool(name).is_some() => prompts::call_directly(name),
            None => prompts::no_tool(name),
        };
        self.append(&Message::failed(id, failed))
    }

    /// Runs `tool` for the model's tool call `id`, as a call of the tool's
    /// kind.
    pub fn run_tool(&mut self, tool: &Tool, id: &str, arguments: &Value) {
        let call = CallId(Uuid::new_v4().to_string());
        self.run_tool_as(call, tool, id, arguments, self.tip.clone());
    }

    /// Runs `tool` for tool call `id` as call `call`, made from node `from`.
    pub fn run_tool_as(
        &mut self,
        call: CallId,
        tool: &Tool,
        id: &str,
        arguments: &Value,
        from: Option<NodeId>,
    ) {
        let body = tool_body(tool, id, arguments);
        self.make(call, self.branch.clone(), &tool.kind, body, from);
    }

    /// Makes `tool`'s call for tool call `id`, which this decision answers
    /// itself: opened, and closed ok with `content`, at once, so it is on the
    /// log as any call is. Not in flight.
    pub fn answered_tool(
        &mut self,
        tool: &Tool,
        id: &str,
        arguments: &Value,
        content: &[Part],
    ) -> Result<(), String> {
        let call = CallId(Uuid::new_v4().to_string());
        self.answered_tool_as(call, tool, id, arguments, self.tip.clone(), content)
    }

    /// [`answered_tool`] does, as call `call`, made from node `from`.
    ///
    /// [`answered_tool`]: Self::answered_tool
    pub fn answered_tool_as(
        &mut self,
        call: CallId,
        tool: &Tool,
        id: &str,
        arguments: &Value,
        from: Option<NodeId>,
        content: &[Part],
    ) -> Result<(), String> {
        let content = serde_json::to_value(content).map_err(say)?;
        self.list.push(Action::Call(NewCall {
            id: call.clone(),
            kind: tool.kind.clone(),
            branch: self.branch.clone(),
            from,
            body: tool_body(tool, id, arguments),
            ..Default::default()
        }));
        self.list.push(Action::Close(Close {
            body: Some(content),
            ..Close::new(call, Outcome::Ok)
        }));
        Ok(())
    }

    /// Starts the subagent of `config` that `arguments.agent` names, for
    /// the model's tool call `id`, on a new branch named after its call, as an
    /// empty root of the
    /// default worker; its call carries its `agent` and `config`, which the
    /// call's entry makes its config, and whose `worker` its branch gets.
    /// With no `agent`, a copy of the caller starts instead, at node `at`,
    /// with this branch's worker. Either is called with `{content, depth}`,
    /// the task, and its depth one below `config`'s. A blocking one's call carries the
    /// `tool_call_id`, and its close is the result. A `background` one's
    /// carries `background: true` and is made from no node, so a
    /// compaction keeps it, and a result naming its handle, the branch's
    /// name, is appended at once. One [`Config::subagent`] refuses starts
    /// not, and the result says why.
    pub fn run_subagent(
        &mut self,
        id: &str,
        arguments: &Value,
        at: Option<NodeId>,
        config: &Config,
    ) -> Result<(), String> {
        let subagent = match config.subagent(arguments) {
            Ok(subagent) => subagent,
            Err(refused) => return self.append(&Message::failed(id, refused)),
        };
        let call = CallId(Uuid::new_v4().to_string());
        let handle = BranchName(call.0.clone());
        let mut body = self.fork_for(&handle, subagent, arguments, at, config);
        if arguments["background"] == true {
            body["background"] = json!(true);
            self.make(call, handle.clone(), BRANCH, body, None);
            let name = subagent.map_or(prompts::A_COPY, |subagent| &subagent.name);
            return self.append(&Message::tool(id, prompts::working_as(name, &handle.0)));
        }
        body["tool_call_id"] = json!(id);
        self.make(call, handle, BRANCH, body, self.tip.clone());
        Ok(())
    }

    /// Starts a blocking subagent as [`run_subagent`] does, for tool call
    /// `id`, as call `call` made from node `from`, unless
    /// [`Config::subagent`] refuses it.
    ///
    /// [`run_subagent`]: Self::run_subagent
    pub fn subagent_as(
        &mut self,
        call: CallId,
        id: &str,
        arguments: &Value,
        at: Option<NodeId>,
        from: Option<NodeId>,
        config: &Config,
    ) -> Result<(), String> {
        let subagent = config.subagent(arguments)?;
        let handle = BranchName(call.0.clone());
        let mut body = self.fork_for(&handle, subagent, arguments, at, config);
        body["tool_call_id"] = json!(id);
        self.make(call, handle, BRANCH, body, from);
        Ok(())
    }

    /// Forks branch `handle` for `subagent`, or a copy of the caller at
    /// node `at`, and the body of its call.
    fn fork_for(
        &mut self,
        handle: &BranchName,
        subagent: Option<&Subagent>,
        arguments: &Value,
        at: Option<NodeId>,
        config: &Config,
    ) -> Value {
        let (tip, worker) = match subagent {
            Some(_) => (None, DEFAULT.into()),
            None => (at, self.worker.clone()),
        };
        self.list.push(Action::Fork(Fork {
            branch: handle.clone(),
            tip,
            worker,
        }));
        let mut body = json!({"content": arguments["task"], "depth": config.depth + 1});
        if let Some(agent) = subagent.and_then(|subagent| subagent.agent.as_ref()) {
            body["agent"] = json!(agent);
        }
        if let Some(patch) = subagent.and_then(|subagent| subagent.config.as_ref()) {
            body["config"] = patch.clone();
        }
        body
    }

    /// Makes a call of `kind`, such as an `interrupt`.
    pub fn call(&mut self, kind: &str, body: Value) {
        self.call_on(self.branch.clone(), kind, body, self.tip.clone());
    }

    /// Makes call `id`, which answers no tool call: tool `name` of `server`
    /// with `arguments`.
    pub fn call_server(&mut self, id: CallId, server: &str, name: &str, arguments: Value) {
        let body = json!({"server": server, "name": name, "arguments": arguments});
        self.make(id, self.branch.clone(), MCP, body, self.tip.clone());
    }

    fn call_on(&mut self, branch: BranchName, kind: &str, body: Value, from: Option<NodeId>) {
        let call = CallId(Uuid::new_v4().to_string());
        self.make(call, branch, kind, body, from);
    }

    fn make(
        &mut self,
        id: CallId,
        branch: BranchName,
        kind: &str,
        body: Value,
        from: Option<NodeId>,
    ) {
        match background(kind, &body) {
            true => self.working += 1,
            false => self.in_flight += 1,
        }
        self.list.push(Action::Call(NewCall {
            id,
            kind: kind.into(),
            branch,
            from,
            body,
            ..Default::default()
        }));
    }

    /// The request is closed, by an action before.
    pub fn closed(&self) -> bool {
        self.closed
    }

    /// Closes the request with `body`.
    pub fn finish(&mut self, body: impl Serialize) -> Result<(), String> {
        let body = serde_json::to_value(body).map_err(say)?;
        self.close(Close {
            body: Some(body),
            ..Close::new(self.request.clone(), Outcome::Ok)
        });
        Ok(())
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

/// The body of `tool`'s call for tool call `id`.
fn tool_body(tool: &Tool, id: &str, arguments: &Value) -> Value {
    let mut body = json!({"name": tool.name, "arguments": arguments, "tool_call_id": id});
    if let Some(server) = &tool.server {
        body["server"] = json!(server);
    }
    body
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
