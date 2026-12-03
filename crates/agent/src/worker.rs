use actor_host::{Executor, Run};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use substructure::{Command, NodeId};

use crate::error::say;
use crate::rules::{reads_attachment, tool_result};
use crate::{
    Actions, CLIENT, Config, Message, ModelCall, SUMMARISE, Tool, Toolbox, Turn, command,
    compacted, fold, path, summarise, summarises, user,
};

/// What the summary of a path cut short by an overflow says of the rest.
const LEFT_OUT: &str = "It leaves out the last steps, which made the conversation too long \
    for the model.";

/// The default worker. Each decision runs with the config of its branch's
/// path. A path with none, a new session's or a fresh subagent's, starts
/// with its branch's agent's, read with an `agent` call; a forked one has
/// its caller's. Nothing else reads an agent but a `config` request that
/// names one, or a model, so a catalog edit or an MCP server's new tools
/// reach a path only when asked.
pub struct Worker(pub Toolbox);

/// The default worker's state on a branch.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// The base64 bytes of the images and PDFs its path has shown, which a
    /// forked subagent's path holds too.
    pub shown: u64,
    /// 0 for a branch asked from outside, else one below its caller's.
    pub depth: u64,
    /// The handles of the detached subagents it started whose answers it
    /// has not had.
    pub working: Vec<String>,
    /// The tokens its last model call used, input, cache and output; 0
    /// once it is compacted.
    pub used: u64,
    /// The node its last answered model call was made from, whose path is
    /// known to fit the model's context; none once it is compacted.
    pub fits: Option<NodeId>,
    /// Since it was last compacted, the tokens its first model call used,
    /// or 0 before that call; none if it never was.
    pub compacted: Option<u64>,
    /// Others', such as a remote worker's built on this one, kept as they
    /// are.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

impl Worker {
    /// A request with a `config` body changes the path's config, one with
    /// a `compact` body asks for a summary, and any other is a turn. A new
    /// branch takes its depth and what it counts as shown from its first
    /// request, as a subagent's says. Refused if the branch's state can't
    /// be read.
    pub async fn decide(&self, run: &Run) -> Result<Actions, String> {
        let turn = Turn::read(run).await?;
        let mut state = match &turn.branch.state {
            Some(kept) => State::deserialize(kept)
                .map_err(|error| format!("the branch's state can't be read: {error}"))?,
            None => State {
                shown: turn
                    .request
                    .as_ref()
                    .map_or(0, |r| r["shown"].as_u64().unwrap_or(0)),
                depth: turn.depth(),
                ..State::default()
            },
        };
        let mut actions = Actions::new(&turn);
        if let Some(request) = &turn.request {
            if summarises(request) {
                actions = summarise(&turn);
            } else if let Some(change) = request.get("config") {
                let changed = self.change(run, &turn, &mut actions, change, state.depth);
                if let Err(reason) = changed.await {
                    actions.fail(reason);
                }
            } else if let Some(config) = self.config(run, &turn, &mut actions, state.depth).await? {
                self.turn(run, &turn, &mut actions, &config, &mut state)
                    .await?
            }
        }
        actions.state = Some(json!(state));
        Ok(actions)
    }

    /// The config of the turn's path; with none, its branch's agent's for
    /// `depth`, read with an `agent` call and appended whole. None while it
    /// is read.
    pub async fn config(
        &self,
        run: &Run,
        turn: &Turn,
        actions: &mut Actions,
        depth: u64,
    ) -> Result<Option<Config>, String> {
        if let Some(config) = fold(run, self.0.blobs(), turn.branch.tip.as_ref()).await? {
            return Ok(Some(config));
        }
        let read = json!({"agent": turn.branch.worker, "depth": depth});
        let Some((hash, config)) = self.0.read_agent(turn, actions, read).await? else {
            return Ok(None);
        };
        actions.config(&hash, true);
        Ok(Some(config))
    }

    /// Proposes what the `config` request `change` asks, and finishes it.
    /// An agent it names is read for `depth` with an `agent` call, and
    /// appended whole, as is the branch's agent's on a path with no config;
    /// the rest is an update of the path's config. An `llm` or `model` is
    /// read for the path's agent, and the update takes the `limits` and
    /// `max_tokens` read with them, unless it asks `max_tokens`. Its `tools`
    /// and `deferred` are a client's, and replace the client's in each.
    /// Refused, with nothing appended, if it is not an object, asks
    /// `limits`, or a tool that is not a client's, or merged is not a
    /// config, or asks more `max_tokens` than the model writes.
    pub async fn change(
        &self,
        run: &Run,
        turn: &Turn,
        actions: &mut Actions,
        change: &Value,
        depth: u64,
    ) -> Result<(), String> {
        let mut update = change.as_object().cloned().ok_or("a config is an object")?;
        let named = match update.remove("agent") {
            Some(Value::String(name)) => Some(name),
            Some(_) => return Err("agent is an agent's name".into()),
            None => None,
        };
        if update.contains_key("limits") {
            return Err("limits are the model's, read with it".into());
        }
        let name = named.as_deref().unwrap_or(&turn.branch.worker);
        let mut read = json!({"agent": name, "depth": depth});
        for key in ["llm", "model"] {
            match update.get(key) {
                Some(Value::String(asked)) => read[key] = json!(asked),
                Some(_) => return Err(format!("{key} is a name")),
                None => {}
            }
        }
        let asked = |key: &str| match update.get(key) {
            Some(tools) => Vec::<Tool>::deserialize(tools).map(Some).map_err(say),
            None => Ok(None),
        };
        let (tools, deferred) = (asked("tools")?, asked("deferred")?);
        let theirs = |tool: &&Tool| tool.kind == CLIENT && tool.server.is_none();
        if let Some(tool) = tools.iter().chain(&deferred).flatten().find(|t| !theirs(t)) {
            return Err(format!("tool {} is not a client's", tool.name));
        }
        let path = fold(run, self.0.blobs(), turn.branch.tip.as_ref()).await?;
        let switch = update.contains_key("llm") || update.contains_key("model");
        let (full, base) = match path {
            Some(path) if named.is_none() && !switch => (None, path),
            path => {
                let Some((hash, config)) = self.0.read_agent(turn, actions, read).await? else {
                    return Ok(());
                };
                match path {
                    Some(path) if named.is_none() => {
                        let read = serde_json::to_value(&config).map_err(say)?;
                        for key in ["llm", "model", "limits", "max_tokens"] {
                            if key != "max_tokens" || !update.contains_key(key) {
                                update.insert(key.into(), read[key].clone());
                            }
                        }
                        (None, path)
                    }
                    _ => {
                        update.remove("llm");
                        update.remove("model");
                        (Some(hash), config)
                    }
                }
            }
        };
        let offered = clients(base.clone(), tools, deferred)?;
        for (key, offered) in [("tools", offered.tools), ("deferred", offered.deferred)] {
            if update.contains_key(key) {
                update.insert(key.into(), json!(offered));
            }
        }
        let changed = base.merge(&Value::Object(update.clone()))?;
        if let (Some(asked), Some(most)) = (changed.max_tokens, changed.limits.max_output)
            && asked > most
        {
            let model = &changed.model;
            return Err(format!("{model} writes at most {most} tokens, not {asked}"));
        }
        if let Some(hash) = full {
            actions.config(&hash, true);
        }
        if !update.is_empty() {
            self.0.configure(actions, &update, false).await?;
        }
        actions.finish(update);
        Ok(())
    }

    /// Appends the request and asks the model; appends each tool result as
    /// it closes, a waited subagent's answer included; follows the model's
    /// answer with the tools of `config`, the path's, starting subagents as
    /// `state` says; and asks the model again whenever the request is left
    /// idle. A request first answers the tool calls an
    /// earlier one left open, and a detached subagent's answer is its
    /// subagent's no longer working. What is shown adds to `state.shown`.
    ///
    /// It compacts the branch instead of asking the model when
    /// [`Config::compacts`] says so after the last call, and when a call
    /// fails as too long: it asks for a summary of the path to the tip, or
    /// after an overflow to the node the last answered call was made from,
    /// whose request fit; with none since the last compaction, the request
    /// fails. Then it starts the branch again from `config`, whole, the
    /// summary, the path's files, named, and the request's message if the
    /// path ends with it.
    pub async fn turn(
        &self,
        run: &Run,
        turn: &Turn,
        actions: &mut Actions,
        config: &Config,
        state: &mut State,
    ) -> Result<(), String> {
        let Some(request) = &turn.request else {
            return Ok(());
        };
        let call = &ModelCall {
            cache_key: Some(run.session.clone()),
        };
        if !turn.model_asked() && !turn.compacted() {
            for id in &turn.unanswered {
                let ended = "The request ended before this call did.";
                actions.append(&Message::failed(id, ended));
            }
            let handle = &request["subagent"]["handle"];
            state.working.retain(|working| handle != working.as_str());
            match user(request) {
                Ok(message) => {
                    let shown = &mut state.shown;
                    let message = self.0.attach(message, |file| config.not_shown(file, shown));
                    actions.append(&message.await?);
                }
                Err(reason) => actions.fail(reason),
            }
        }
        let agent = &turn.branch.worker;
        for closed in &turn.closed {
            if let Some(usage) = closed.usage() {
                state.used = usage.total();
                state.fits = closed.call.from.clone();
                if state.compacted == Some(0) {
                    state.compacted = Some(state.used);
                }
            }
            match (closed.answer(), closed.summary(), tool_result(closed)) {
                (Some(Ok(answer)), ..) => self.0.follow(actions, &answer, config, state).await?,
                (Some(Err(reason)), ..) if closed.overflowed() => match state.fits.clone() {
                    Some(fits) => actions.compact(agent, call, SUMMARISE, Some(fits)),
                    None => actions.fail(reason),
                },
                (Some(Err(reason)), ..) | (_, Some(Err(reason)), _) => actions.fail(reason),
                (_, Some(Ok(summary)), _) => {
                    let mut summary = format!("The conversation so far, in summary:\n\n{summary}");
                    if closed.call.from != turn.branch.tip {
                        summary = format!("{summary}\n\n{LEFT_OUT}");
                    }
                    let path = path(run, turn.branch.tip.as_ref()).await?;
                    let (summary, last) = compacted(Message::user(summary), &path);
                    let summary = self.0.attach(summary, |file| Some(config.name(file)));
                    actions.reset(None);
                    self.0.configure(actions, config, true).await?;
                    actions.append(&summary.await?);
                    state.shown = 0;
                    state.used = 0;
                    state.fits = None;
                    state.compacted = Some(0);
                    // A path that ends with a user's message ends with the
                    // request's, attached again on the new root.
                    if last.is_some() {
                        let shown = &mut state.shown;
                        let message = self
                            .0
                            .attach(user(request)?, |file| config.not_shown(file, shown));
                        actions.append(&message.await?);
                    }
                }
                (_, _, Some(result)) if reads_attachment(closed) => actions.append(&result),
                (_, _, Some(result)) => {
                    let shown = &mut state.shown;
                    let result = self.0.attach(result, |file| config.not_shown(file, shown));
                    actions.append(&result.await?);
                }
                _ => {}
            }
        }
        for result in actions.answer_waits(&turn.queued, state) {
            let shown = &mut state.shown;
            let result = self.0.attach(result, |file| config.not_shown(file, shown));
            actions.append(&result.await?);
        }
        if actions.idle() && config.compacts(state.used, state.compacted) {
            actions.compact(agent, call, SUMMARISE, actions.tip());
        }
        actions.ask_if_idle(call);
        config.clamp(&mut actions.list);
        Ok(())
    }
}

/// `config` with its client tools replaced by `tools`, if given, and its
/// deferred ones by `deferred`. Refused if two tools have one name.
fn clients(
    mut config: Config,
    tools: Option<Vec<Tool>>,
    deferred: Option<Vec<Tool>>,
) -> Result<Config, String> {
    let theirs = |tool: &Tool| tool.kind == CLIENT;
    if tools.is_some() {
        config.tools.retain(|tool| !theirs(tool));
    }
    if deferred.is_some() {
        config.deferred.retain(|tool| !theirs(tool));
    }
    for (asked, defer) in [(tools, false), (deferred, true)] {
        for tool in asked.into_iter().flatten() {
            config.offer(tool, defer)?;
        }
    }
    config.tools.sort_by(|a, b| a.name.cmp(&b.name));
    config.deferred.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(config)
}

#[async_trait]
impl Executor for Worker {
    async fn run(&self, run: Run) -> Command {
        command(&run, self.decide(&run).await)
    }
}
